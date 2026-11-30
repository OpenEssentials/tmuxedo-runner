//! `tmuxedo preview`: live previews from the terminal (docs/protocol.md
//! "Live previews", design previews-and-schedules.md §1 TUI row), with the
//! CLI's own `tmx_` token.
//!
//! - `tmuxedo preview [list] [--json] [--machine M]`: running previews and the
//!   ports offered on your machines (`GET /api/machines/{id}/previews?offered=1`,
//!   `read`). Ignored ports are left out by the server.
//! - `tmuxedo preview open <machine>[:<pane>] <port>`: make one
//!   (`POST /api/machines/{id}/previews`, `write`) and print its page and a
//!   terminal QR code of it. The page (`/previews/{id}`) signs you in and goes
//!   on to the preview; no ticket is ever printed.
//! - `tmuxedo preview stop <id>`: stop one (`DELETE /api/previews/{id}`).
//! - `tmuxedo preview ask <port> [--name N] [--pane P]`: an agent asks the
//!   person to look at a port its pane listens on (the local runner's
//!   `preview.ask`; D-PS4 (b)). Offered, never opened.
//!
//! Everything the server answers is decoded defensively and every text
//! reaches the terminal through [`safe`].

use super::changes::{enc, split_target};
use super::tui::browse::safe;
use super::tui::shares::{now_ms, time_left};
use super::{api, api_error, load_cli_config, machines, parse_args, resolve_machine, CliConfig};
use crate::config::http_base;
use serde_json::{json, Value};

pub const HELP: &str = "tmuxedo preview [list] [--json] [--machine M]   running previews and the dev servers you can open
tmuxedo preview open <machine>[:<pane>] <port>   open one (only you can reach it); prints its link and a QR code
tmuxedo preview stop <id>                        stop one at once
tmuxedo preview ask <port> [--name N]            from inside a pane: ask the person to look at a port (they press Open)";

const ROWS_MAX: usize = 100;

#[derive(Debug, PartialEq)]
pub enum Cmd {
    List {
        json: bool,
        machine: Option<String>,
    },
    Open {
        target: String,
        port: u16,
        json: bool,
    },
    Stop {
        id: String,
    },
    Ask {
        port: u16,
        name: Option<String>,
        pane: Option<String>,
    },
    Help,
}

/// A preview id as the server makes them (it goes into a URL path).
pub fn id_ok(s: &str) -> bool {
    s.len() == 10 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn port_of(s: Option<&String>, usage: &str) -> Result<u16, String> {
    s.and_then(|p| p.parse::<u16>().ok())
        .filter(|p| *p > 0)
        .ok_or_else(|| usage.to_string())
}

pub fn parse(rest: &[String]) -> Result<Cmd, String> {
    let a = parse_args(rest);
    if a.has("--help") || a.pos.first().map(String::as_str) == Some("help") {
        return Ok(Cmd::Help);
    }
    let json = a.has("--json");
    match a.pos.first().map(String::as_str) {
        None | Some("list" | "ls") => Ok(Cmd::List {
            json,
            machine: a.f("--machine"),
        }),
        Some("open") => {
            const U: &str = "preview open <machine>[:<pane>] <port> (see `tmuxedo preview`)";
            let target = a.pos.get(1).ok_or(U)?.clone();
            Ok(Cmd::Open {
                target,
                port: port_of(a.pos.get(2), U)?,
                json,
            })
        }
        Some("stop" | "rm") => {
            let id = a
                .pos
                .get(1)
                .ok_or("preview stop <id>: the id is in `tmuxedo preview`")?;
            if !id_ok(id) {
                return Err(format!("{} is not a preview id; see `tmuxedo preview`", safe(id)));
            }
            Ok(Cmd::Stop { id: id.clone() })
        }
        Some("ask") => {
            let port = port_of(a.pos.get(1), "preview ask <port> [--name N]")?;
            let name = a.f("--name").map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            if name.as_ref().is_some_and(|n| n.chars().count() > 40) {
                return Err("--name: at most 40 characters".into());
            }
            Ok(Cmd::Ask {
                port,
                name,
                pane: a.f("--pane"),
            })
        }
        Some(v) => Err(format!("preview: unknown verb {}\n{HELP}", safe(v))),
    }
}

fn text(v: &Value, max: usize) -> String {
    v.as_str()
        .map(|s| safe(s).chars().take(max).collect::<String>())
        .unwrap_or_default()
}

/// The page that opens a preview for its owner (signs in first if needed).
pub fn page_url(server: &str, id: &str) -> String {
    format!("{}/previews/{}", http_base(server), enc(id))
}

/// One machine's answer as lines: running previews, then what can be opened.
pub fn render_machine(machine: &str, v: &Value, server: &str, now: u64) -> String {
    let m = safe(machine);
    let mut out = String::new();
    let running: Vec<&Value> = v["previews"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["id"].as_str().is_some_and(id_ok))
        .take(ROWS_MAX)
        .collect();
    let offline = v["online"] == false;
    for p in &running {
        let id = p["id"].as_str().unwrap_or("");
        let until = p["expiresAt"].as_str().and_then(crate::chat::log::parse_iso_ms);
        let state = if offline {
            format!("{m} offline")
        } else {
            format!("only you · {}", time_left(until, now))
        };
        out.push_str(&format!(
            "▶ {} · port {} on {m} · {state} · id {id}\n  {}\n",
            text(&p["name"], 40),
            p["port"].as_u64().unwrap_or(0),
            page_url(server, id)
        ));
    }
    let open_ports: Vec<(String, u64)> = running
        .iter()
        .map(|p| {
            (
                p["session"].as_str().unwrap_or("").to_string(),
                p["port"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    for o in v["offered"].as_array().into_iter().flatten().take(ROWS_MAX) {
        let (s, port) = (o["session"].as_str().unwrap_or(""), o["port"].as_u64().unwrap_or(0));
        if port == 0 || open_ports.iter().any(|(rs, rp)| rs == s && *rp == port) {
            continue;
        }
        let asked = if o["asked"] == true {
            " · the agent asks you to look"
        } else {
            ""
        };
        let place = o["place"]
            .as_str()
            .map(|p| format!(" in {}", safe(p)))
            .unwrap_or_default();
        out.push_str(&format!(
            "▷ {} started · port {port}{place} on {m}{asked}\n  open it: tmuxedo preview open {m}:{} {port}\n",
            text(&o["name"], 40),
            safe(s)
        ));
    }
    out
}

/// A refusal as one inert sentence.
pub fn refusal(code: u16, v: &Value) -> String {
    match (code, v["error"]["code"].as_str().unwrap_or("")) {
        (401, _) => "Sign in first: tmuxedo login".into(),
        (403, "insufficient_scope") => format!(
            "{} Sign in again (tmuxedo login) for a token that can.",
            safe(&api_error(v))
        ),
        (404, "previews_off") => "Previews are not set up on this server.".into(),
        _ => safe(&api_error(v)),
    }
}

fn get(cfg: &CliConfig, mid: &str) -> Result<Value, String> {
    let (code, v) = api(
        cfg,
        "GET",
        &format!("/api/machines/{}/previews?offered=1", enc(mid)),
        None,
    )?;
    if code != 200 {
        return Err(refusal(code, &v));
    }
    Ok(v)
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

/// The created preview as words, its page and a QR code of the page.
pub fn render_opened(p: &Value, server: &str, now: u64) -> String {
    let id = p["id"].as_str().filter(|i| id_ok(i)).unwrap_or("");
    let link = page_url(server, id);
    let until = p["expiresAt"].as_str().and_then(crate::chat::log::parse_iso_ms);
    let mut out = format!(
        "▶ {} · port {} · only you · {}\n{link}\n",
        text(&p["name"], 40),
        p["port"].as_u64().unwrap_or(0),
        time_left(until, now)
    );
    for l in crate::pair::qr_lines(&link) {
        out.push_str(&l);
        out.push('\n');
    }
    out.push_str(&format!(
        "Scan it with your phone, or open the link: it asks you to sign in. Stop it with: tmuxedo preview stop {id}\n"
    ));
    out
}

pub fn run(rest: &[String]) -> Result<(), String> {
    let cmd = parse(rest)?;
    if let Cmd::Ask { port, name, pane } = cmd {
        let pane = pane
            .or_else(|| std::env::var("TMUXEDO_PANE_ID").ok())
            .filter(|p| !p.is_empty())
            .ok_or("preview ask runs inside a tmuxedo pane ($TMUXEDO_PANE_ID), or name one with --pane")?;
        let v = super::call_local("preview.ask", json!({ "pane": pane, "port": port, "name": name }))?;
        let r = v
            .get("result")
            .ok_or_else(|| format!("runner: {}", safe(&api_error(&v))))?;
        if r["offered"] == true {
            println!("Asked: the person sees \"Open preview\" for port {port}. Nothing is open until they press it.");
        } else {
            println!(
                "Asked: when port {port} is listening in this pane (within a minute), the person sees \"Open preview\". \
Only ports this pane's own processes listen on can be offered."
            );
        }
        return Ok(());
    }
    if cmd == Cmd::Help {
        println!("{HELP}");
        return Ok(());
    }
    let cfg = load_cli_config()?;
    let now = now_ms();
    match cmd {
        Cmd::Help | Cmd::Ask { .. } => Ok(()),
        Cmd::List { json, machine } => {
            let ms = machines(&cfg)?;
            let ms: Vec<Value> = match machine {
                Some(want) => vec![resolve_machine(&ms, &want)?],
                None => ms,
            };
            let mut all = vec![];
            let mut out = String::new();
            for m in ms.iter().take(ROWS_MAX) {
                let Some(mid) = m["id"].as_str() else { continue };
                let name = m["name"].as_str().unwrap_or(mid);
                let v = match get(&cfg, mid) {
                    Ok(v) => v,
                    Err(e) if json => {
                        all.push(json!({ "machineId": mid, "error": e }));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if v["enabled"] == false {
                    return Err("Previews are not set up on this server.".into());
                }
                out.push_str(&render_machine(name, &v, &cfg.server, now));
                all.push(
                    json!({ "machineId": mid, "machine": name, "previews": v["previews"], "offered": v["offered"] }),
                );
            }
            if json {
                print_json(&Value::Array(all));
            } else if out.is_empty() {
                println!("No previews. When a dev server starts in a session, it shows up here and in the terminal's top bar.");
            } else {
                print!("{out}");
            }
            Ok(())
        }
        Cmd::Open { target, port, json } => {
            let (want, pane) = split_target(&target);
            let m = resolve_machine(&machines(&cfg)?, &want)?;
            let mid = m["id"].as_str().ok_or("machine without id")?.to_string();
            let pane = match pane {
                Some(p) => p,
                None => {
                    let v = get(&cfg, &mid)?;
                    let hits: Vec<String> = v["offered"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|o| o["port"].as_u64() == Some(port as u64))
                        .filter_map(|o| o["session"].as_str().map(str::to_owned))
                        .collect();
                    match hits.as_slice() {
                        [one] => one.clone(),
                        [] => {
                            return Err(format!(
                                "Nothing listens on port {port} in a session on {}. See `tmuxedo preview`.",
                                safe(&want)
                            ))
                        }
                        _ => {
                            return Err(format!(
                                "Port {port} is open in several sessions; name one: {}:<pane> {port}",
                                safe(&want)
                            ))
                        }
                    }
                }
            };
            let (code, v) = api(
                &cfg,
                "POST",
                &format!("/api/machines/{}/previews", enc(&mid)),
                Some(json!({ "session": pane, "port": port })),
            )?;
            if code != 200 && code != 201 {
                return Err(refusal(code, &v));
            }
            if json {
                let p = &v["preview"];
                print_json(&json!({ "preview": p, "page": page_url(&cfg.server, p["id"].as_str().unwrap_or("")) }));
            } else {
                print!("{}", render_opened(&v["preview"], &cfg.server, now));
            }
            Ok(())
        }
        Cmd::Stop { id } => {
            let (code, v) = api(&cfg, "DELETE", &format!("/api/previews/{}", enc(&id)), None)?;
            if code != 200 {
                return Err(refusal(code, &v));
            }
            println!("Stopped: its address answers nobody now.");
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
        crate::chat::log::parse_iso_ms("2026-11-08T09:00:00.000Z").unwrap()
    }

    #[test]
    fn verbs_parse() {
        assert_eq!(
            parse(&argv("")).unwrap(),
            Cmd::List {
                json: false,
                machine: None
            }
        );
        assert_eq!(
            parse(&argv("list --json --machine box")).unwrap(),
            Cmd::List {
                json: true,
                machine: Some("box".into())
            }
        );
        assert_eq!(
            parse(&argv("open box:w1:p2 5173")).unwrap(),
            Cmd::Open {
                target: "box:w1:p2".into(),
                port: 5173,
                json: false
            }
        );
        assert_eq!(
            parse(&argv("stop abcdefgh12")).unwrap(),
            Cmd::Stop {
                id: "abcdefgh12".into()
            }
        );
        assert_eq!(
            parse(&argv("ask 6006 --name storybook")).unwrap(),
            Cmd::Ask {
                port: 6006,
                name: Some("storybook".into()),
                pane: None
            }
        );
        assert_eq!(parse(&argv("help")).unwrap(), Cmd::Help);
        assert!(parse(&argv("open box")).is_err());
        assert!(parse(&argv("open box 0")).is_err());
        assert!(parse(&argv("open box 70000")).is_err());
        assert!(parse(&argv("stop ../x")).unwrap_err().contains("not a preview id"));
        assert!(parse(&argv("stop ABCDEFGH12")).is_err());
        assert!(parse(&argv("ask")).is_err());
        assert!(parse(&argv(&format!("ask 80 --name {}", "x".repeat(41)))).is_err());
        assert!(parse(&argv("frobnicate")).is_err());
    }

    #[test]
    fn a_machine_lists_running_then_offered() {
        let v = json!({
            "enabled": true, "online": true,
            "previews": [{"id": "abcdefgh12", "session": "w1:p1", "port": 5173, "name": "dev", "expiresAt": "2026-11-08T12:00:00.000Z"}],
            "offered": [
                {"session": "w1:p1", "port": 5173, "name": "dev", "place": "shop"},
                {"session": "w1:p2", "port": 6006, "name": "storybook", "place": "shop", "asked": true}
            ]
        });
        assert_eq!(
            render_machine("box", &v, "https://example.com", now()),
            "▶ dev · port 5173 on box · only you · 3 h left · id abcdefgh12\n  https://example.com/previews/abcdefgh12\n\
▷ storybook started · port 6006 in shop on box · the agent asks you to look\n  open it: tmuxedo preview open box:w1:p2 6006\n"
        );
        let off = json!({"online": false, "previews": [{"id": "abcdefgh12", "port": 5173, "name": "dev", "expiresAt": "2026-11-08T12:00:00.000Z"}]});
        assert!(render_machine("box", &off, "https://example.com", now()).contains("box offline"));
    }

    #[test]
    fn opened_prints_the_page_and_a_qr_never_a_ticket() {
        let p = json!({"id": "abcdefgh12", "port": 5173, "name": "dev", "expiresAt": "2026-11-08T12:00:00.000Z", "url": "https://p-abcdefgh12.example.page/"});
        let out = render_opened(&p, "wss://example.com/gw", now());
        assert!(
            out.starts_with("▶ dev · port 5173 · only you · 3 h left\nhttps://example.com/previews/abcdefgh12\n"),
            "{out}"
        );
        assert!(
            out.contains('█') || out.contains('▀') || out.contains('▄'),
            "a QR code is drawn"
        );
        assert!(!out.contains("#t=") && !out.contains("pt1."));
        assert!(out.ends_with("tmuxedo preview stop abcdefgh12\n"));
    }

    #[test]
    fn hostile_answers_are_inert() {
        let v = json!({
            "previews": [{"id": "../../x", "port": 1, "name": "x"}],
            "offered": [{"session": "w1:p1", "port": 80, "name": "a\u{1b}[2Jb", "place": "\u{7}"}]
        });
        let t = render_machine("m\u{1b}", &v, "https://example.com", now());
        assert!(
            !t.contains('\u{1b}') && !t.contains('\u{7}') && !t.contains("../"),
            "{t}"
        );
        let r = refusal(
            403,
            &json!({"error": {"code": "insufficient_scope", "message": "No \u{1b}[31m"}}),
        );
        assert!(!r.contains('\u{1b}') && r.contains("tmuxedo login"));
        assert_eq!(refusal(401, &json!({})), "Sign in first: tmuxedo login");
    }
}
