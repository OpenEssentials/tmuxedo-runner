//! `tmuxedo share`: sessions you share with one named person (Phase 27,
//! design sharing-and-integrations.md §7), from the terminal, with the CLI's
//! own `tmx_` token.
//!
//! - `tmuxedo share [list] [--json]`: your live shares: which session, with
//!   whom, Watch or Type, how long is left (`GET /api/shares?shared=byme`, `read`).
//! - `tmuxedo share with-me [--json]`: sessions others shared with you, each
//!   with the web link that opens it (`GET /api/shares?shared=me`, `read`).
//! - `tmuxedo share create <machine>[:<pane>] <email> [--type] [--minutes N]`:
//!   asks the server to share one session (`POST /api/shares`).
//! - `tmuxedo share stop <id>` (or `revoke`): asks it to stop one
//!   (`DELETE /api/shares/{id}`).
//!
//! The server keeps creating and stopping a share to a signed-in browser
//! (`session_only`), and creating one needs the owner's passkey step-up,
//! which a CLI token cannot give. This command asks anyway, so it works the
//! day the server allows it, and when refused says so in one sentence with
//! the machine's page, where the Share control in the top bar does it. There
//! is no other way round: nothing here weakens the step-up.
//!
//! Everything the server answers is decoded defensively and every text
//! reaches the terminal through [`safe`].

use super::changes::{enc, pick_pane, split_target};
use super::tui::browse::safe;
use super::tui::shares::{open_url, time_left, Shares};
use super::{api, api_error, load_cli_config, machines, parse_args, resolve_machine, CliConfig};
use crate::config::http_base;
use serde_json::{json, Value};

pub const HELP: &str =
    "tmuxedo share [list] [--json]            your live shares: session, with whom, Watch or Type, time left
tmuxedo share with-me [--json]           sessions others shared with you, and the link that opens each
tmuxedo share create <machine>[:<pane>] <email> [--type] [--minutes N] [--json]
                                         share one session with one person who has an account
                                         (Watch unless --type; 60 minutes unless --minutes, 5 to 10080)
tmuxedo share stop <id>                  stop sharing it (also: revoke); their view closes at once
Creating a share needs a signed-in browser and your passkey; when the server refuses
this CLI, it prints the machine's page, where Share in the top bar does it.";

/// Most rows printed from any list the server sends.
const ROWS_MAX: usize = 100;
pub const MINUTES_MIN: u64 = 5;
pub const MINUTES_MAX: u64 = 7 * 24 * 60;

#[derive(Debug, PartialEq)]
pub enum Cmd {
    List {
        json: bool,
    },
    WithMe {
        json: bool,
    },
    Create {
        target: String,
        email: String,
        role: &'static str,
        minutes: u64,
        json: bool,
    },
    Stop {
        id: String,
        json: bool,
    },
    Help,
}

/// The email shape the server accepts (server/shares.ts parseEmail).
pub fn email_ok(e: &str) -> bool {
    match e.split_once('@') {
        Some((a, b)) => {
            e.len() <= 320 && !a.is_empty() && !b.is_empty() && !b.contains('@') && !e.chars().any(char::is_whitespace)
        }
        None => false,
    }
}

/// A share id kept only if it is id-shaped (it goes into a URL path).
pub fn id_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn parse(rest: &[String]) -> Result<Cmd, String> {
    let a = parse_args(rest);
    if a.has("--help") || a.pos.first().map(String::as_str) == Some("help") {
        return Ok(Cmd::Help);
    }
    let json = a.has("--json");
    match a.pos.first().map(String::as_str) {
        None | Some("list" | "ls") => Ok(Cmd::List { json }),
        Some("with-me") => Ok(Cmd::WithMe { json }),
        Some("create" | "add" | "new") => {
            let (Some(target), Some(email)) = (a.pos.get(1), a.pos.get(2)) else {
                return Err("share create <machine>[:<pane>] <email> [--type] [--minutes N]".into());
            };
            let email = email.trim().to_string();
            if !email_ok(&email) {
                return Err(format!(
                    "{} is not an email address: use the one they sign in with",
                    safe(&email)
                ));
            }
            let minutes = match a.f("--minutes") {
                None => 60,
                Some(m) => m
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (MINUTES_MIN..=MINUTES_MAX).contains(n))
                    .ok_or("--minutes: a share lasts between 5 minutes and a week (5 to 10080)")?,
            };
            Ok(Cmd::Create {
                target: target.clone(),
                email,
                role: if a.has("--type") { "type" } else { "watch" },
                minutes,
                json,
            })
        }
        Some("stop" | "revoke" | "rm") => {
            let id = a.pos.get(1).ok_or("share stop <id>: the id is in `tmuxedo share`")?;
            if !id_ok(id) {
                return Err(format!("{} is not a share id; see `tmuxedo share`", safe(id)));
            }
            Ok(Cmd::Stop { id: id.clone(), json })
        }
        Some(v) => Err(format!("share: unknown verb {}\n{HELP}", safe(v))),
    }
}

fn text(v: &Value, max: usize) -> String {
    v.as_str()
        .map(|s| safe(s).chars().take(max).collect::<String>())
        .unwrap_or_default()
}

fn until_ms(s: &Value) -> Option<u64> {
    s["expiresAt"].as_str().and_then(crate::chat::log::parse_iso_ms)
}

fn role_words(s: &Value) -> &'static str {
    if s["role"] == "type" {
        "can type"
    } else {
        "watch only"
    }
}

fn shares_of(v: &Value) -> Vec<Value> {
    v["shares"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["id"].as_str().is_some_and(id_ok))
        .take(ROWS_MAX)
        .cloned()
        .collect()
}

/// The machine's page on the web, where the Share control lives.
pub fn machine_url(server: &str, machine_id: Option<&str>) -> String {
    match machine_id {
        Some(m) => format!("{}/machines/{}", http_base(server), enc(m)),
        None => format!("{}/machines", http_base(server)),
    }
}

/// `tmuxedo share`: a table, or the sentence for none. `names` maps machine ids to names.
pub fn render_list(shares: &[Value], names: &dyn Fn(&str) -> String, server: &str, now_ms: u64) -> String {
    if shares.is_empty() {
        return format!(
            "You are not sharing any sessions. Share one with Share in the session's top bar: {}\n",
            machine_url(server, None)
        );
    }
    let mut out = format!(
        "{:<20} {:<16} {:<28} {:<10} {:<14} ID\n",
        "SESSION", "MACHINE", "WITH", "CAN", "LEFT"
    );
    for s in shares {
        out.push_str(&format!(
            "{:<20} {:<16} {:<28} {:<10} {:<14} {}\n",
            text(&s["sessionName"], 40),
            names(s["machineId"].as_str().unwrap_or("")),
            text(&s["guest"]["email"], 64),
            if s["role"] == "type" { "type" } else { "watch" },
            time_left(until_ms(s), now_ms),
            text(&s["id"], 64)
        ));
    }
    out
}

/// `tmuxedo share with-me`: one line per session and the link that opens it.
pub fn render_with_me(v: &Value, server: &str, now_ms: u64) -> String {
    let rows = Shares::from_json(&Value::Null, &json!({ "shares": shares_of(v) })).with_me;
    if rows.is_empty() {
        return "Nobody is sharing a session with you right now.\n".into();
    }
    let web = http_base(server);
    let mut out = String::new();
    for r in rows {
        let how = if r.role == "type" { "you can type" } else { "watch only" };
        out.push_str(&format!(
            "{} · shared by {} · {how} · {}\n  {}\n",
            safe(&r.session),
            safe(&r.owner),
            time_left(r.until_ms, now_ms),
            open_url(&web, &r.id)
        ));
    }
    out.push_str("A shared session opens in a signed-in browser or the phone app.\n");
    out
}

/// What `create` says once the session is shared.
pub fn render_created(s: &Value, now_ms: u64) -> String {
    format!(
        "Shared {} with {}: {}, {}. They find it under \"Shared with me\" when they sign in.\nStop it with: tmuxedo share stop {}\n",
        text(&s["sessionName"], 40),
        text(&s["guest"]["email"], 64),
        role_words(s),
        time_left(until_ms(s), now_ms),
        text(&s["id"], 64)
    )
}

/// A refusal as one inert sentence; `web_only` is what the web does instead.
pub fn refusal(code: u16, v: &Value, web_only: &str) -> String {
    let c = v["error"]["code"].as_str().unwrap_or("");
    match (code, c) {
        (401, _) => "Sign in first: tmuxedo login".into(),
        (403, "session_only" | "session_required" | "step_up_required") => web_only.to_string(),
        (403, "insufficient_scope") => format!(
            "{} Sign in again (tmuxedo login) for a token that can.",
            safe(&api_error(v))
        ),
        _ => safe(&api_error(v)),
    }
}

/// The sentence for a create the server keeps to the web.
pub fn create_on_web(server: &str, machine_id: &str) -> String {
    format!(
        "Sharing a session needs a signed-in browser and your passkey, which this CLI cannot give. Share it from the session's top bar (Share): {}",
        machine_url(server, Some(machine_id))
    )
}

/// The sentence for a stop the server keeps to the web.
pub fn stop_on_web(server: &str, machine_id: Option<&str>) -> String {
    format!(
        "Stopping a share needs a signed-in browser. Open the session's Shared badge and choose Stop sharing: {}",
        machine_url(server, machine_id)
    )
}

fn get_shares(cfg: &CliConfig, which: &str) -> Result<Value, String> {
    let (code, v) = api(cfg, "GET", &format!("/api/shares?shared={which}"), None)?;
    if code != 200 {
        return Err(refusal(code, &v, &safe(&api_error(&v))));
    }
    Ok(v)
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

pub fn run(rest: &[String]) -> Result<(), String> {
    let cmd = parse(rest)?;
    if cmd == Cmd::Help {
        println!("{HELP}");
        return Ok(());
    }
    let cfg = load_cli_config()?;
    let now = super::tui::shares::now_ms();
    match cmd {
        Cmd::Help => Ok(()),
        Cmd::List { json } => {
            let list = shares_of(&get_shares(&cfg, "byme")?);
            if json {
                print_json(&Value::Array(list));
                return Ok(());
            }
            // Machine names only when there is something to name; an id otherwise.
            let ms = if list.is_empty() {
                vec![]
            } else {
                machines(&cfg).unwrap_or_default()
            };
            let names = |id: &str| {
                ms.iter()
                    .find(|m| m["id"].as_str() == Some(id))
                    .and_then(|m| m["name"].as_str())
                    .map(|n| safe(n).chars().take(32).collect())
                    .unwrap_or_else(|| safe(id).chars().take(32).collect())
            };
            print!("{}", render_list(&list, &names, &cfg.server, now));
            Ok(())
        }
        Cmd::WithMe { json } => {
            let v = get_shares(&cfg, "me")?;
            if json {
                print_json(&Value::Array(shares_of(&v)));
            } else {
                print!("{}", render_with_me(&v, &cfg.server, now));
            }
            Ok(())
        }
        Cmd::Create {
            target,
            email,
            role,
            minutes,
            json,
        } => {
            let (want, pane) = split_target(&target);
            let m = resolve_machine(&machines(&cfg)?, &want)?;
            let mid = m["id"].as_str().ok_or("machine without id")?.to_string();
            let pane = match pane {
                Some(p) => p,
                None => {
                    let (code, v) = api(&cfg, "GET", &format!("/api/v1/machines/{}/panes", enc(&mid)), None)?;
                    if code != 200 {
                        return Err(refusal(code, &v, &safe(&api_error(&v))));
                    }
                    pick_pane(&v).ok_or("This machine has no sessions open.")?
                }
            };
            let body = json!({ "machineId": mid, "paneId": pane, "email": email, "role": role, "minutes": minutes });
            let (code, v) = api(&cfg, "POST", "/api/shares", Some(body))?;
            if code != 200 && code != 201 {
                return Err(refusal(code, &v, &create_on_web(&cfg.server, &mid)));
            }
            if json {
                print_json(&v["share"]);
            } else {
                print!("{}", render_created(&v["share"], now));
            }
            Ok(())
        }
        Cmd::Stop { id, json } => {
            // Found in your own live list first: the right sentence when it is not
            // yours or has ended, and the machine's page if the web must do it.
            let mine = shares_of(&get_shares(&cfg, "byme")?);
            let Some(s) = mine.iter().find(|s| s["id"].as_str() == Some(id.as_str())) else {
                return Err(format!("You have no live share {}; see `tmuxedo share`", safe(&id)));
            };
            let (code, v) = api(&cfg, "DELETE", &format!("/api/shares/{}", enc(&id)), None)?;
            if code != 200 {
                return Err(refusal(code, &v, &stop_on_web(&cfg.server, s["machineId"].as_str())));
            }
            if json {
                print_json(&v);
            } else if v["revoked"] == true {
                println!(
                    "Stopped sharing {} with {}: their view closed.",
                    text(&s["sessionName"], 40),
                    text(&s["guest"]["email"], 64)
                );
            } else {
                println!("That share had already ended.");
            }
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

    fn now() -> u64 {
        crate::chat::log::parse_iso_ms("2026-11-07T09:00:00.000Z").unwrap()
    }

    fn share() -> Value {
        json!({"id": "s1", "machineId": "m1", "paneId": "w1:p2", "sessionName": "build", "role": "watch",
            "expiresAt": "2026-11-07T09:45:00.000Z", "guest": {"email": "guest@example.com", "name": "Guest"}, "owner": {"name": "Owner"}})
    }

    #[test]
    fn verbs_parse() {
        assert_eq!(parse(&argv("")).unwrap(), Cmd::List { json: false });
        assert_eq!(parse(&argv("list --json")).unwrap(), Cmd::List { json: true });
        assert_eq!(parse(&argv("with-me")).unwrap(), Cmd::WithMe { json: false });
        assert_eq!(
            parse(&argv("create box:w1:p2 guest@example.com --type --minutes 30")).unwrap(),
            Cmd::Create {
                target: "box:w1:p2".into(),
                email: "guest@example.com".into(),
                role: "type",
                minutes: 30,
                json: false
            }
        );
        assert_eq!(
            parse(&argv("create box guest@example.com")).unwrap(),
            Cmd::Create {
                target: "box".into(),
                email: "guest@example.com".into(),
                role: "watch",
                minutes: 60,
                json: false
            }
        );
        assert_eq!(
            parse(&argv("revoke s_1 --json")).unwrap(),
            Cmd::Stop {
                id: "s_1".into(),
                json: true
            }
        );
        assert_eq!(parse(&argv("--help")).unwrap(), Cmd::Help);
        assert!(parse(&argv("create box")).is_err());
        assert!(parse(&argv("create box not-an-email"))
            .unwrap_err()
            .contains("not an email"));
        assert!(parse(&argv("create box a@b --minutes 4"))
            .unwrap_err()
            .contains("between 5 minutes"));
        assert!(parse(&argv("create box a@b --minutes 10081")).is_err());
        assert!(parse(&argv("stop")).is_err());
        assert!(parse(&argv("stop ../x")).unwrap_err().contains("not a share id"));
        assert!(parse(&argv("frobnicate")).is_err());
    }

    #[test]
    fn list_is_a_table_and_empty_points_at_the_web() {
        let mut t = share();
        t["id"] = json!("s2");
        t["role"] = json!("type");
        t["expiresAt"] = json!("2026-11-07T12:00:00.000Z");
        let names = |id: &str| if id == "m1" { "box".to_string() } else { id.to_string() };
        let out = render_list(&[share(), t], &names, "https://example.com/", now());
        let want = "SESSION              MACHINE          WITH                         CAN        LEFT           ID\n\
build                box              guest@example.com            watch      45 min left    s1\n\
build                box              guest@example.com            type       3 h left       s2\n";
        assert_eq!(out, want);
        assert_eq!(
            render_list(&[], &names, "wss://example.com/gw", now()),
            "You are not sharing any sessions. Share one with Share in the session's top bar: https://example.com/machines\n"
        );
    }

    #[test]
    fn with_me_has_the_link_that_opens_each() {
        let v = json!({"shares": [share(), {"sessionName": "no id"}]});
        assert_eq!(
            render_with_me(&v, "https://example.com", now()),
            "build · shared by Owner · watch only · 45 min left\n  https://example.com/shared/s1\n\
A shared session opens in a signed-in browser or the phone app.\n"
        );
        assert_eq!(
            render_with_me(&json!({}), "https://example.com", now()),
            "Nobody is sharing a session with you right now.\n"
        );
    }

    #[test]
    fn created_says_who_what_and_how_to_stop() {
        assert_eq!(
            render_created(&share(), now()),
            "Shared build with guest@example.com: watch only, 45 min left. They find it under \"Shared with me\" when they sign in.\n\
Stop it with: tmuxedo share stop s1\n"
        );
    }

    #[test]
    fn refusals_name_the_web_for_what_only_it_does() {
        let web = create_on_web("https://example.com", "m 1");
        assert!(web.ends_with("https://example.com/machines/m%201"), "{web}");
        let so = json!({"error": {"code": "session_only", "message": "Sharing a session is done from a signed-in browser."}});
        assert_eq!(refusal(403, &so, &web), web);
        let su = json!({"error": {"code": "step_up_required", "message": "x"}});
        assert_eq!(refusal(403, &su, &web), web);
        assert_eq!(refusal(401, &so, &web), "Sign in first: tmuxedo login");
        let nobody = json!({"error": {"code": "no_such_account", "message": "Nobody with that email has an account."}});
        assert_eq!(refusal(404, &nobody, &web), "Nobody with that email has an account.");
        let scope = json!({"error": {"code": "insufficient_scope", "message": "This token cannot see machines."}});
        assert!(refusal(403, &scope, &web).contains("tmuxedo login"));
        assert!(stop_on_web("https://example.com", None).ends_with("https://example.com/machines"));
    }

    #[test]
    fn hostile_answers_are_inert() {
        let mut s = share();
        s["sessionName"] = json!("x\u{1b}[2Jy");
        s["guest"]["email"] = json!("a\u{7}@b");
        let names = |id: &str| id.to_string();
        let t = render_list(&[s.clone()], &names, "https://example.com", now()) + &render_created(&s, now());
        assert!(!t.contains('\u{1b}') && !t.contains('\u{7}'), "{t}");
        // A path-shaped id is never listed (it would go into a URL).
        assert!(shares_of(&json!({"shares": [{"id": "../x"}]})).is_empty());
    }
}
