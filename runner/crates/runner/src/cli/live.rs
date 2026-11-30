//! `tmuxedo live …`: live view from the terminal (docs/design/live-view.md §8).
//!
//! - `live list [--json]` — the live sources on this machine (the runner's
//!   `live.sources`): windows, simulators, devices, the test pattern.
//! - `live open <source>` — the web link that opens the Live panel on that
//!   source (`<web>/machines/<id>?live=<source>`). Nothing streams in the
//!   terminal; watching and control happen in the browser or the app.

use serde_json::{json, Value};

const USAGE: &str = "live list [--json] | open <source>";

/// What `tmuxedo live` was asked.
#[derive(Debug, PartialEq, Eq)]
pub enum Cmd {
    List { json: bool },
    Open { source: String },
}

pub fn parse(rest: &[String]) -> Result<Cmd, String> {
    let a = super::parse_args(rest.get(1..).unwrap_or_default());
    match rest.first().map(String::as_str) {
        None | Some("list") => Ok(Cmd::List { json: a.has("--json") }),
        Some("open") => match a.pos.as_slice() {
            [s] if !s.trim().is_empty() => Ok(Cmd::Open { source: s.clone() }),
            _ => Err("live open <source> (see `tmuxedo live list`)".into()),
        },
        _ => Err(USAGE.into()),
    }
}

pub fn run(rest: &[String]) -> Result<(), String> {
    match parse(rest)? {
        Cmd::List { json } => {
            let sources = sources()?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "sources": sources })).unwrap_or_default()
                );
            } else {
                print!("{}", table(&sources));
            }
            Ok(())
        }
        Cmd::Open { source } => {
            let sources = sources()?;
            if !sources.iter().any(|s| s["id"] == source.as_str()) {
                return Err(format!(
                    "no live source {source} on this machine (see `tmuxedo live list`)"
                ));
            }
            let m = result(super::call_local("runner.machine", json!({}))?)?;
            let link = open_link(m["web"].as_str(), m["machine_id"].as_str(), &source)?;
            println!("{link}");
            Ok(())
        }
    }
}

fn result(v: Value) -> Result<Value, String> {
    match v.get("result") {
        Some(r) => Ok(r.clone()),
        None => Err(format!("runner: {}", v["error"]["message"].as_str().unwrap_or("error"))),
    }
}

fn sources() -> Result<Vec<Value>, String> {
    let r = result(super::call_local("live.sources", json!({}))?)?;
    Ok(r["sources"].as_array().cloned().unwrap_or_default())
}

/// The sources as a table: id, kind, size, name, and "view only" for a source
/// that takes no input.
pub fn table(sources: &[Value]) -> String {
    if sources.is_empty() {
        return "no live sources on this machine\n".into();
    }
    let rows: Vec<[String; 4]> = sources
        .iter()
        .map(|s| {
            let size = match (s["width"].as_u64(), s["height"].as_u64()) {
                (Some(w), Some(h)) => format!("{w}x{h}"),
                _ => "-".into(),
            };
            let mut name = s["name"].as_str().unwrap_or("").to_string();
            if s["input"] == false {
                name.push_str("  (view only)");
            }
            [
                s["id"].as_str().unwrap_or("").into(),
                s["kind"].as_str().unwrap_or("").into(),
                size,
                name,
            ]
        })
        .collect();
    let head = ["ID", "KIND", "SIZE", "NAME"].map(String::from);
    let w: Vec<usize> = (0..3)
        .map(|i| {
            rows.iter()
                .chain([&head])
                .map(|r| r[i].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for r in [&head].into_iter().chain(rows.iter()) {
        let line = format!(
            "{:<a$}  {:<b$}  {:<c$}  {}",
            r[0],
            r[1],
            r[2],
            r[3],
            a = w[0],
            b = w[1],
            c = w[2]
        );
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// `<web>/machines/<machine>?live=<source>`: opens the docked Live panel (the
/// sheet on a phone) on that source.
pub fn open_link(web: Option<&str>, machine: Option<&str>, source: &str) -> Result<String, String> {
    let web = web
        .map(|w| w.trim_end_matches('/'))
        .filter(|w| !w.is_empty())
        .ok_or("this runner has no server configured")?;
    let machine = machine
        .filter(|m| !m.is_empty())
        .ok_or("the runner is not connected yet (no machine id); try again in a moment")?;
    Ok(format!("{web}/machines/{}?live={}", enc(machine), enc(source)))
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses_list_and_open() {
        assert_eq!(parse(&[]), Ok(Cmd::List { json: false }));
        assert_eq!(parse(&args("list")), Ok(Cmd::List { json: false }));
        assert_eq!(parse(&args("list --json")), Ok(Cmd::List { json: true }));
        assert_eq!(
            parse(&args("open window:7")),
            Ok(Cmd::Open {
                source: "window:7".into()
            })
        );
        assert!(parse(&args("open")).is_err());
        assert!(parse(&args("open a b")).is_err());
        assert!(parse(&args("watch window:7")).is_err());
    }

    #[test]
    fn the_link_opens_the_panel_on_the_source() {
        assert_eq!(
            open_link(Some("https://example.com/"), Some("m_1"), "test:pattern").unwrap(),
            "https://example.com/machines/m_1?live=test%3Apattern"
        );
        assert_eq!(
            open_link(Some("http://192.0.2.10:3000"), Some("m 1"), "sim:A B/C").unwrap(),
            "http://192.0.2.10:3000/machines/m%201?live=sim%3AA%20B%2FC"
        );
        assert!(open_link(None, Some("m_1"), "x").unwrap_err().contains("no server"));
        assert!(open_link(Some("https://example.com"), Some(""), "x")
            .unwrap_err()
            .contains("not connected"));
    }

    #[test]
    fn the_table_lines_up_and_says_view_only() {
        let s = vec![
            json!({"id": "test:pattern", "kind": "test", "name": "Test pattern", "width": 320, "height": 180}),
            json!({"id": "window:7", "kind": "window", "name": "Editor", "width": 1280, "height": 800, "input": false}),
        ];
        assert_eq!(
            table(&s),
            "ID            KIND    SIZE      NAME\n\
             test:pattern  test    320x180   Test pattern\n\
             window:7      window  1280x800  Editor  (view only)\n"
        );
        assert_eq!(table(&[]), "no live sources on this machine\n");
    }
}
