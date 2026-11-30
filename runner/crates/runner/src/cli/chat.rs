//! `tmuxedo chat …`: structured chats on this machine from the local socket
//! (Phase 18c), so an agent can read and drive another agent's chat without
//! an API token. Typed events (`chat.read`), not screen text.
//!
//! Access (the owner's decision): open between agents on this machine, as
//! panes are, with no per-session limits. What stays the person's: answering
//! a needs-you item (`chat.respond`) and turning on Auto-approve; the runner
//! refuses both on the local socket (`RunOptions::local_answers`), and this
//! module offers neither.

use super::{call_local, parse_args, print_local, verb_to_request, Args};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// How long `chat wait` waits without `--timeout`.
pub const DEFAULT_WAIT_MS: u64 = 10 * 60 * 1000;
const POLL: Duration = Duration::from_millis(200);

/// What `chat wait --until` waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    /// No turn is running: the chat is idle, parked, closed or in a terminal.
    TurnDone,
    /// The chat has a needs-you item open (the person answers it).
    Needs,
}

impl Until {
    pub fn parse(s: &str) -> Result<Until, String> {
        match s.replace('_', "-").as_str() {
            "turn-done" | "done" | "idle" => Ok(Until::TurnDone),
            "needs" | "needs-you" | "blocked" => Ok(Until::Needs),
            o => Err(format!("chat wait --until {o}: turn-done or needs")),
        }
    }
    fn name(self) -> &'static str {
        match self {
            Until::TurnDone => "turn_done",
            Until::Needs => "needs",
        }
    }
    /// Is a chat with this `session.status` there?
    pub fn reached(self, status: &str) -> bool {
        match self {
            Until::TurnDone => matches!(status, "idle" | "parked" | "closed" | "terminal"),
            Until::Needs => status == "needs_you",
        }
    }
}

/// Who a message from here is by, as the chat shows it.
pub fn sender() -> String {
    match tmuxedo_holder::env_var("PANE_ID") {
        Some(p) => format!("agent in pane {p}"),
        None => "this machine's CLI".into(),
    }
}

pub fn main(rest: &[String]) -> Result<(), String> {
    let Some(verb) = rest.first() else {
        return Err("chat list|get|read|wait|send; see `tmuxedo help`".into());
    };
    let a = parse_args(&rest[1..]);
    let (method, params) = verb_to_request("chat", verb, &a)?;
    match verb.as_str() {
        "wait" => wait(&a, &params),
        "read" if a.has("--text") => {
            let r = result(call_local(&method, params)?)?;
            print!("{}", events_text(&r["events"]));
            Ok(())
        }
        _ => print_local(&method, params),
    }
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

/// `chat wait`: poll `chat.get` until the chat reaches one of `--until` (both by
/// default), then print `{reached, session, needs}`. Errors on the timeout.
fn wait(a: &Args, get: &Value) -> Result<(), String> {
    let mut until = a
        .all("--until")
        .iter()
        .map(|u| Until::parse(u))
        .collect::<Result<Vec<_>, _>>()?;
    if until.is_empty() {
        until = vec![Until::TurnDone, Until::Needs];
    }
    let timeout = Duration::from_millis(a.num("--timeout").unwrap_or(DEFAULT_WAIT_MS));
    let end = Instant::now() + timeout;
    loop {
        let r = result(call_local("chat.get", get.clone())?)?;
        let status = r["session"]["status"].as_str().unwrap_or("").to_string();
        if let Some(u) = until.iter().find(|u| u.reached(&status)) {
            let out = json!({ "type": "chat_wait", "reached": u.name(), "session": r["session"], "needs": r["needs"] });
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            return Ok(());
        }
        if Instant::now() >= end {
            return Err(format!("timeout: the chat is still {status}"));
        }
        std::thread::sleep(POLL.min(end.saturating_duration_since(Instant::now())));
    }
}

/// `chat read --text`: the conversation as plain lines: messages in full, one
/// line for each tool, needs-you item and turn end.
pub fn events_text(events: &Value) -> String {
    let mut out = String::new();
    for e in events.as_array().map(Vec::as_slice).unwrap_or_default() {
        let s = |k: &str| e[k].as_str().unwrap_or("");
        let line = match s("type") {
            "message.user" => {
                let by = match e["by"].as_str() {
                    Some(b) => format!(" ({b})"),
                    None => String::new(),
                };
                format!("> {}{by}", s("text"))
            }
            "message.done" => s("text").to_string(),
            "tool.started" => format!("[tool] {}", s("title")),
            "needs.opened" => format!("[needs you] {}", e["item"]["title"].as_str().unwrap_or("")),
            "needs.resolved" => format!("[needs you: {}]", s("outcome")),
            "turn.done" => match e["error"].as_str() {
                Some(err) => format!("[turn {}: {err}]", s("status")),
                None => format!("[turn {}]", s("status")),
            },
            "notice" => format!("[notice] {}", s("text")),
            "session.closed" => "[closed]".to_string(),
            _ => continue,
        };
        out.push_str(&line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Args {
        parse_args(&s.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
    }

    #[test]
    fn chat_verbs_map_to_runner_methods() {
        let (m, p) = verb_to_request("chat", "read", &args("c-1 --from-seq 5 --limit 20 --text")).unwrap();
        assert_eq!(
            (m.as_str(), &p),
            ("chat.read", &json!({"session_id":"c-1","from_seq":5,"limit":20}))
        );
        let (m, p) = verb_to_request("chat", "send", &args("c-1 run the tests")).unwrap();
        assert_eq!(m, "chat.send");
        assert_eq!(p["text"], "run the tests");
        assert!(p.get("fresh_stepup").is_none() && p.get("mode").is_none());
        assert_eq!(verb_to_request("chat", "list", &args("")).unwrap().0, "chat.list");
        assert_eq!(
            verb_to_request("chat", "wait", &args("c-1 --until needs")).unwrap().0,
            "chat.get"
        );
        assert!(verb_to_request("chat", "wait", &args("c-1 --until nope")).is_err());
        assert!(verb_to_request("chat", "send", &args("c-1")).is_err());
    }

    /// The person's verbs are not CLI verbs: no `chat respond`, no `chat mode`,
    /// no `chat start` (whose mode could be Auto-approve).
    #[test]
    fn no_chat_verb_answers_or_sets_a_mode() {
        for verb in ["respond", "mode", "start", "answer", "approve", "allow"] {
            assert!(verb_to_request("chat", verb, &args("c-1 x")).is_err(), "{verb}");
        }
        // And no verb anywhere sends a step-up.
        for (g, v, rest) in [
            ("chat", "send", "c-1 auto_approve"),
            ("chat", "read", "c-1"),
            ("chat", "wait", "c-1"),
            ("agent", "prompt", "w1:p1 hi"),
        ] {
            let (_, p) = verb_to_request(g, v, &args(rest)).unwrap();
            assert!(p.get("fresh_stepup").is_none(), "{g} {v}: {p}");
        }
    }

    #[test]
    fn until_states() {
        assert!(Until::TurnDone.reached("idle") && Until::TurnDone.reached("parked"));
        assert!(!Until::TurnDone.reached("working") && !Until::TurnDone.reached("needs_you"));
        assert!(Until::Needs.reached("needs_you") && !Until::Needs.reached("idle"));
        assert_eq!(Until::parse("turn_done").unwrap(), Until::TurnDone);
    }

    #[test]
    fn read_as_text() {
        let ev = json!([
            {"seq":1,"type":"session.opened"},
            {"seq":2,"type":"message.user","text":"hi","by":"agent in pane w1:p2"},
            {"seq":3,"type":"turn.started"},
            {"seq":4,"type":"tool.started","title":"Run `ls`"},
            {"seq":5,"type":"needs.opened","item":{"title":"Run `rm x`"}},
            {"seq":6,"type":"message.done","text":"line one\nline two"},
            {"seq":7,"type":"turn.done","status":"completed"}
        ]);
        assert_eq!(
            events_text(&ev),
            "> hi (agent in pane w1:p2)\n[tool] Run `ls`\n[needs you] Run `rm x`\nline one\nline two\n[turn completed]\n"
        );
    }
}
