//! The built-in translator for Claude Code's structured mode (`claude -p
//! --input-format stream-json --output-format stream-json --verbose
//! --include-partial-messages`, docs/design/agent-chat.md §2.1.1, §8.2).
//!
//! In: one stdout line (a JSON object). Out: normalised chat events. Pure
//! apart from `exists` (did a file exist before a write), so the golden
//! transcript in tests/chat_claude.rs pins it.
//!
//! Decisions do not travel on stdout: they come through the same hooks as
//! the terminal (the PermissionRequest hold, and PreToolUse on
//! AskUserQuestion), and [`needs_item`] / [`reply`] turn a held hook into a
//! needs-you item and an answer back into the hook's output.

use super::mask::strip_controls;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use tmuxedo_protocol::chat::{
    AgentReady, Attachment, ChatBody, Diff, FileChange, LimitWindow, Location, McpServerState, NeedsItem, PlanEntry,
    Question, QuestionOption, MAX_LIMIT_WINDOWS, MAX_READY_LIST, MAX_TOOL_ATTACHMENTS, MAX_TOOL_NAME, MAX_TOOL_OUTPUT,
    MAX_TOOL_SUBJECT,
};

/// One translated event and the sub-agent it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct Emit {
    pub body: ChatBody,
    pub agent_path: Option<String>,
}

fn top(body: ChatBody) -> Emit {
    Emit { body, agent_path: None }
}

/// What the translator remembers between lines (persisted with the session,
/// so a runner restart mid-turn carries on where it was).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TState {
    /// The CLI's session id (from `system/init`).
    #[serde(default)]
    pub vendor_session: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// The message being streamed, and how many text blocks of it began.
    #[serde(default)]
    pub msg: Option<String>,
    #[serde(default)]
    pub msg_blocks: u32,
    /// Text blocks already completed, per message id.
    #[serde(default)]
    pub done_blocks: BTreeMap<String, u32>,
    /// Tools started and not finished: tool id → tool name.
    #[serde(default)]
    pub tools: BTreeMap<String, String>,
    /// An interrupt was sent: the turn ends as `interrupted`.
    #[serde(default)]
    pub interrupting: bool,
    /// Lines this version could not show.
    #[serde(default)]
    pub unknown: u64,
    /// Files an edit tool is changing: tool id → (path, whether it existed
    /// when the tool was announced). Reported in `files.changed` once the
    /// tool succeeded (a denied or failed edit changed nothing).
    #[serde(default)]
    pub edits: BTreeMap<String, (String, bool)>,
    /// API retries in this turn: only the first is shown (the real CLI retries
    /// an authentication failure ten times over three minutes). All are
    /// counted, and `turn.done` carries the count as `usage.retryCount`.
    #[serde(default)]
    pub retries: u32,
    /// The newest [`MAX_TURN_RETRIES`] retries of this turn, as `turn.done`
    /// carries them in `usage.retries`: `{attempt, delayMs?, status?, error}`.
    #[serde(default)]
    pub retry_log: Vec<Value>,
    /// Hooks that failed this turn and were already shown (by name): a hook
    /// that fails on every call shows once per turn, not once per call.
    #[serde(default)]
    pub hooks_failed: BTreeSet<String>,
    /// The `system` lines of this turn that give no row (hook start and
    /// success, status, task bookkeeping, a hook's repeat failures, subtypes
    /// not known yet), by subtype: `turn.done` carries them as
    /// `usage.systemCounts`, at most [`MAX_SYSTEM_COUNTS`] subtypes.
    #[serde(default)]
    pub system_counts: BTreeMap<String, u64>,
    /// More about the calls in `tools`: what was asked (a fingerprint) and
    /// which helper asked. A separate map, so a state written before it
    /// existed still loads.
    #[serde(default)]
    pub open: BTreeMap<String, OpenTool>,
    /// Calls a person or a rule said no to, whose result has not arrived yet.
    #[serde(default)]
    pub denials: Vec<Denial>,
    /// When the thinking block being streamed began (the host's clock).
    #[serde(default)]
    pub think_start: Option<u64>,
    /// How long each finished thinking block of the streamed message took, in order.
    #[serde(default)]
    pub thought_ms: Vec<u64>,
    /// Why each call in this turn was refused (tool id → the CLI's
    /// `system` / `permission_denied` message), for `turn.done`'s
    /// `permissionDenials`.
    #[serde(default)]
    pub denied_why: BTreeMap<String, String>,
    /// [`fingerprint`] of the last `agent.ready` sent: a CLI start that
    /// reports the same is not sent again.
    #[serde(default)]
    pub ready: Option<String>,
    /// MCP servers already reported unusable (name → status), so a restart
    /// that finds them the same says nothing new.
    #[serde(default)]
    pub mcp_told: BTreeMap<String, String>,
    /// The plan-limit windows the CLI has reported (`rate_limit_event`), by
    /// window name: the chat's latest limits (`chat.get` → `limits`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub limits: BTreeMap<String, LimitWindow>,
    /// The host's clock for the line being translated (milliseconds): the
    /// translator stays pure, so the host sets it before [`TState::line`].
    #[serde(skip)]
    pub now_ms: u64,
    /// When each running tool last gave a `tool.progress` (the host's clock),
    /// so a long tool reports at most once per [`PROGRESS_EVERY_MS`].
    #[serde(skip)]
    pub progress_at: BTreeMap<String, u64>,
    /// Each model's context window (tokens), as a turn's `result` reported
    /// it, so `agent.context` can say how full the context is.
    #[serde(default)]
    pub windows: BTreeMap<String, u64>,
    /// The main agent's latest request, not yet sent as `agent.context`.
    #[serde(skip)]
    pub ctx: Option<Ctx>,
    /// When the last `agent.context` went out (the host's clock).
    #[serde(skip)]
    pub ctx_at: Option<u64>,
}

/// What one request to the model used (see [`TState::context`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ctx {
    pub input: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub output: Option<u64>,
    pub model: Option<String>,
}

/// The least time between two `agent.context` events for one chat.
pub const CONTEXT_EVERY_MS: u64 = 30_000;

/// The least time between two `tool.progress` events for one call.
pub const PROGRESS_EVERY_MS: u64 = 30_000;

/// A call that was announced and has no result yet.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OpenTool {
    /// [`fingerprint`] of the call's input.
    #[serde(default)]
    pub input: String,
    /// The helper the call belongs to (its parent tool id).
    #[serde(default)]
    pub parent: Option<String>,
}

/// A refusal waiting for the call it is about (see [`TState::deny`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Denial {
    /// The call's id, when the hook that asked named it.
    #[serde(default)]
    pub tool_id: Option<String>,
    pub name: String,
    /// [`fingerprint`] of the input the hook showed.
    pub input: String,
}

/// A short, stable name for a JSON value: equal values (whatever the order
/// of their keys) have the same one. It ties a hook's `tool_input` to the
/// call the stream announced with the same input.
pub fn fingerprint(v: &Value) -> String {
    fn walk(v: &Value, out: &mut String, depth: usize) {
        match v {
            Value::Object(o) if depth < 32 => {
                let mut keys: Vec<&String> = o.keys().collect();
                keys.sort();
                out.push('{');
                for k in keys {
                    out.push_str(&Value::String(k.clone()).to_string());
                    out.push(':');
                    walk(&o[k], out, depth + 1);
                    out.push(',');
                }
                out.push('}');
            }
            Value::Array(a) if depth < 32 => {
                out.push('[');
                for x in a {
                    walk(x, out, depth + 1);
                    out.push(',');
                }
                out.push(']');
            }
            x => out.push_str(&x.to_string()),
        }
    }
    use sha2::Digest;
    let mut canon = String::new();
    walk(v, &mut canon, 0);
    hex::encode(&sha2::Sha256::digest(canon.as_bytes())[..12])
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// How many of a turn's API retries `turn.done` lists (the newest; `retryCount` counts them all).
pub const MAX_TURN_RETRIES: usize = 20;

/// How many `system` subtypes `turn.done`'s `systemCounts` holds.
pub const MAX_SYSTEM_COUNTS: usize = 32;

/// Cut a string to `max` bytes on a char boundary (keeping the head).
pub fn cut(t: &str, max: usize) -> String {
    if t.len() <= max {
        return t.to_string();
    }
    let mut end = max;
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &t[..end])
}

/// The last `max` bytes (tool output: the end is what matters).
pub fn tail(t: &str, max: usize) -> String {
    if t.len() <= max {
        return t.to_string();
    }
    let mut start = t.len() - max;
    while !t.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &t[start..])
}

pub(super) fn one_line(t: &str, max: usize) -> String {
    let first = t.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let more = t.trim().lines().count() > 1;
    let mut out = cut(first, max);
    if more && !out.ends_with('…') {
        out.push('…');
    }
    out
}

/// Long strings inside a tool input are cut (the card shows "Show all"
/// from the terminal; the chat is not a log viewer).
pub(super) fn cut_input(v: &Value, depth: usize) -> Value {
    match v {
        Value::String(t) => Value::String(cut(t, 4096)),
        Value::Array(a) if depth < 8 => Value::Array(a.iter().take(200).map(|x| cut_input(x, depth + 1)).collect()),
        Value::Object(o) if depth < 8 => {
            Value::Object(o.iter().map(|(k, x)| (k.clone(), cut_input(x, depth + 1))).collect())
        }
        Value::Array(_) | Value::Object(_) => Value::String("…".into()),
        x => x.clone(),
    }
}

/// The first `max` characters.
fn cut_chars(t: &str, max: usize) -> String {
    match t.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &t[..end]),
        None => t.to_string(),
    }
}

/// The object of a call as one line: no control sequences, a line break
/// shown as `⏎`, at most [`MAX_TOOL_SUBJECT`] characters. `None` when empty.
pub(super) fn subject_line(t: &str) -> Option<String> {
    let clean = strip_controls(t);
    let line = clean.trim().lines().map(str::trim_end).collect::<Vec<_>>().join("⏎");
    Some(cut_chars(&line, MAX_TOOL_SUBJECT)).filter(|l| !l.is_empty())
}

/// What a tool call is (docs/design/chat-tools.md §3, §14).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolFacts {
    /// The ACP kind (one of nine).
    pub kind: &'static str,
    /// A whole line in the past tense, for a reader that knows no `subject`.
    pub title: String,
    /// The tool's own name ("Bash"; for an MCP tool, without its server).
    pub name: String,
    /// The MCP server.
    pub server: Option<String>,
    /// The object of the call: the reader writes the verb, in the right tense.
    pub subject: Option<String>,
    /// A refinement of `kind`.
    pub variant: Option<&'static str>,
}

/// The facts of a tool call. `created`: a write to a path that does not exist yet.
pub fn tool_facts(name: &str, input: &Value, created: bool) -> ToolFacts {
    let path = || {
        let p = s(input, "file_path");
        if p.is_empty() {
            s(input, "notebook_path").to_string()
        } else {
            p.to_string()
        }
    };
    let mut server = None;
    let mut own = name;
    // kind, variant, title, subject
    let (kind, variant, title, subject): (&'static str, Option<&'static str>, String, String) = match name {
        "Bash" => {
            let c = s(input, "command");
            ("execute", None, format!("Ran `{}`", one_line(c, 80)), c.to_string())
        }
        "Read" => ("read", None, format!("Read `{}`", path()), path()),
        "Edit" | "MultiEdit" | "NotebookEdit" => ("edit", None, format!("Edited `{}`", path()), path()),
        "Write" => (
            "edit",
            created.then_some("create"),
            format!("Wrote `{}`", path()),
            path(),
        ),
        "Grep" => {
            let p = s(input, "pattern");
            (
                "search",
                None,
                format!("Searched for `{}`", one_line(p, 60)),
                p.to_string(),
            )
        }
        "Glob" => {
            let p = s(input, "pattern");
            (
                "search",
                Some("glob"),
                format!("Looked for `{}`", one_line(p, 60)),
                p.to_string(),
            )
        }
        "LS" => {
            let p = s(input, "path");
            ("read", Some("list"), format!("Listed `{p}`"), p.to_string())
        }
        "WebFetch" => {
            let u = s(input, "url");
            ("fetch", None, format!("Fetched {}", one_line(u, 80)), u.to_string())
        }
        "WebSearch" => {
            let q = s(input, "query");
            (
                "fetch",
                Some("web_search"),
                format!("Searched the web for “{}”", one_line(q, 60)),
                q.to_string(),
            )
        }
        "Task" | "Agent" => {
            let d = s(input, "description");
            (
                "other",
                Some("agent"),
                format!("Started a helper: {}", one_line(d, 60)),
                d.to_string(),
            )
        }
        "TodoWrite" => ("think", Some("plan"), "Updated the plan".into(), String::new()),
        "AskUserQuestion" => ("other", Some("question"), "Asked a question".into(), String::new()),
        "ExitPlanMode" => ("think", Some("plan"), "Proposed a plan".into(), String::new()),
        n if n.starts_with("mcp__") => {
            let mut parts = n.splitn(3, "__").skip(1);
            let srv = parts.next().unwrap_or("");
            let tool = parts.next().unwrap_or("");
            server = Some(srv).filter(|x| !x.is_empty());
            if !tool.is_empty() {
                own = tool;
            }
            ("other", Some("mcp"), format!("Used {srv} · {tool}"), String::new())
        }
        n => ("other", None, format!("Used {n}"), String::new()),
    };
    let short = |t: &str| cut_chars(strip_controls(t).trim(), MAX_TOOL_NAME);
    ToolFacts {
        kind,
        title: strip_controls(&title).into_owned(),
        name: short(own),
        server: server.map(short),
        subject: subject_line(&subject),
        variant,
    }
}

/// ACP tool kind and the one-line title for a tool call.
pub fn tool_kind_title(name: &str, input: &Value) -> (&'static str, String) {
    let f = tool_facts(name, input, false);
    (f.kind, f.title)
}

/// Which end of a long output says the most: the start of what was read,
/// found or fetched; the end of what a command (or anything else) printed.
fn keeps_head(kind: &str) -> bool {
    matches!(kind, "read" | "search" | "fetch")
}

/// What a tool_result holds besides text: each image's type and size (the
/// bytes stay behind).
fn result_attachments(c: &Value) -> Vec<Attachment> {
    let Value::Array(a) = c else { return vec![] };
    a.iter()
        .filter(|b| s(b, "type") == "image")
        .take(MAX_TOOL_ATTACHMENTS)
        .map(|b| {
            let src = &b["source"];
            let data = s(src, "data");
            let pad = data.bytes().rev().take_while(|&x| x == b'=').count();
            let mime = s(src, "media_type");
            Attachment {
                mime: cut_chars(if mime.is_empty() { "image" } else { mime }, 64),
                bytes: (data.len() / 4 * 3 + (data.len() % 4) * 3 / 4).saturating_sub(pad) as u64,
            }
        })
        .collect()
}

/// A count the CLI's own structured result gives (`tool_use_result` beside
/// the tool_result): files for a file search, lines or matches for a search
/// in files. `None` where it gives none.
fn result_count(name: &str, r: &Value) -> Option<u64> {
    let n = |k: &str| r.get(k).and_then(Value::as_u64);
    match name {
        "Glob" => n("numFiles"),
        "Grep" => match s(r, "mode") {
            "content" => n("numLines"),
            "count" => n("numMatches"),
            _ => n("numFiles"),
        },
        _ => None,
    }
}

/// The exit code a failed command's error text starts with ("Exit code 1").
fn exit_code(text: &str) -> Option<i64> {
    let first = text.lines().next()?.trim();
    let rest = first
        .strip_prefix("Error: ")
        .unwrap_or(first)
        .strip_prefix("Exit code ")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '-').collect();
    digits.parse().ok()
}

/// The text of a tool_result's `content` (a string or text blocks).
fn result_text(c: &Value) -> String {
    match c {
        Value::String(t) => t.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|b| match s(b, "type") {
                "text" => Some(s(b, "text").to_string()),
                "image" => Some("[image]".into()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

impl Ctx {
    fn counted(&self) -> bool {
        self.input.is_some() || self.cache_read.is_some() || self.cache_write.is_some()
    }

    /// Take the counts a `usage` object has; the rest keep their value.
    fn read(&mut self, u: &Value) {
        let n = |k: &str| u.get(k).and_then(Value::as_u64);
        for (slot, k) in [
            (&mut self.input, "input_tokens"),
            (&mut self.cache_read, "cache_read_input_tokens"),
            (&mut self.cache_write, "cache_creation_input_tokens"),
            (&mut self.output, "output_tokens"),
        ] {
            if let Some(x) = n(k) {
                *slot = Some(x);
            }
        }
    }
}

impl TState {
    /// The pending reading as `agent.context` (nothing when there is none).
    fn context(&mut self) -> Vec<Emit> {
        let Some(c) = self.ctx.take() else { return vec![] };
        let used = c.input.unwrap_or(0) + c.cache_read.unwrap_or(0) + c.cache_write.unwrap_or(0);
        let context_pct = c
            .model
            .as_ref()
            .and_then(|m| self.windows.get(m))
            .map(|&w| (used as f64 * 1000.0 / w as f64).round() / 10.0);
        self.ctx_at = Some(self.now_ms);
        vec![top(ChatBody::AgentContext {
            input_tokens: c.input,
            cache_read_tokens: c.cache_read,
            cache_write_tokens: c.cache_write,
            output_tokens: c.output,
            context_pct,
            model: c.model,
        })]
    }

    fn next_done_id(&mut self, msg: &str) -> String {
        let n = self.done_blocks.entry(msg.to_string()).or_insert(0);
        *n += 1;
        format!("{msg}:{n}")
    }

    /// Translate one stdout line. `exists` says whether a path existed
    /// before a write (created vs modified).
    pub fn line(&mut self, v: &Value, exists: &dyn Fn(&str) -> bool) -> Vec<Emit> {
        let parent = v
            .get("parent_tool_use_id")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(str::to_owned);
        match s(v, "type") {
            "system" => self.system(v),
            "stream_event" => {
                if parent.is_some() {
                    return vec![]; // a helper's tokens: its messages arrive whole
                }
                self.stream(&v["event"])
            }
            "assistant" => self.assistant(v, parent, exists),
            "user" => self.user(v, parent),
            "result" => self.result(v),
            // Other documented lines this view does not show.
            "rate_limit_event" => self.rate_limit(v),
            "keep_alive" | "control_response" | "control_request" => vec![],
            "tool_progress" => self.progress(v),
            // Newer CLIs (2.1.x): a recap of tool calls the chat already shows, a
            // suggested next prompt, and control-protocol bookkeeping. Nothing to
            // show; never "can't show".
            "tool_use_summary" | "prompt_suggestion" | "control_cancel_request" | "control_request_progress" => vec![],
            // Sign-in progress: only a failure is worth a line.
            "auth_status" => match v.get("error").and_then(Value::as_str).filter(|e| !e.trim().is_empty()) {
                Some(e) => vec![top(ChatBody::Notice {
                    code: "auth_error".into(),
                    text: format!(
                        "Claude could not sign in: {}. Open in terminal to sign in again.",
                        cut(e.trim(), 200)
                    ),
                    native: Some("auth_status".into()),
                })],
                None => vec![],
            },
            other => {
                self.unknown += 1;
                vec![top(ChatBody::Notice {
                    code: "unknown_event".into(),
                    text: "The agent did something this version of tmuxedo can't show. Open in terminal to see it."
                        .into(),
                    native: Some(cut(other, 64)),
                })]
            }
        }
    }

    /// `rate_limit_event` (docs/protocol.md "Agent status events"):
    /// `rate_limit_info.unifiedWindows.<name> {utilization 0–1, resetsAt
    /// seconds, status}`, or, without it, the one window `rateLimitType`
    /// names from the info's own fields. Merged into the chat's set;
    /// `agent.limits` carries the whole set, and only when something in it
    /// changed (the CLI repeats itself every request).
    fn rate_limit(&mut self, v: &Value) -> Vec<Emit> {
        let Some(info) = v.get("rate_limit_info").filter(|i| i.is_object()) else {
            return vec![];
        };
        let lines: Vec<(&str, &Value)> = match info.get("unifiedWindows").and_then(Value::as_object) {
            Some(ws) => ws.iter().map(|(k, w)| (k.as_str(), w)).collect(),
            None => vec![(s(info, "rateLimitType"), info)],
        };
        let word =
            |x: &str| Some(strip_controls(x).trim().chars().take(64).collect::<String>()).filter(|x| !x.is_empty());
        let mut changed = false;
        for (name, w) in lines {
            let Some(name) = word(name).filter(|_| w.is_object()) else {
                continue;
            };
            let old = self.limits.get(&name);
            if old.is_none() && self.limits.len() >= MAX_LIMIT_WINDOWS {
                continue;
            }
            let used = w
                .get("utilization")
                .and_then(Value::as_f64)
                .filter(|u| u.is_finite() && *u >= 0.0)
                .map(|u| u * 100.0);
            let resets = w
                .get("resetsAt")
                .and_then(Value::as_f64)
                .filter(|t| t.is_finite() && *t > 0.0 && *t < 1e11)
                .map(|t| (t * 1000.0) as u64);
            // A line that leaves a field out keeps what the last one said.
            let next = LimitWindow {
                used_pct: used.or_else(|| old.and_then(|o| o.used_pct)),
                resets_at: resets.or_else(|| old.and_then(|o| o.resets_at)),
                status: word(s(w, "status")).or_else(|| old.and_then(|o| o.status.clone())),
            };
            if old != Some(&next) {
                self.limits.insert(name, next);
                changed = true;
            }
        }
        if !changed {
            return vec![];
        }
        vec![top(ChatBody::AgentLimits {
            windows: self.limits.clone(),
            source: "agent".into(),
        })]
    }

    /// A long tool's heartbeat becomes `tool.progress`: the first at once, then
    /// at most one per [`PROGRESS_EVERY_MS`] per call, and only while the call
    /// is open (nothing after its `tool.done`, nothing for a call never shown).
    fn progress(&mut self, v: &Value) -> Vec<Emit> {
        // The CLI's own heartbeat names itself `<call id>-heartbeat-<n>` and puts the
        // call's id in `parent_tool_use_id` (recorded session, fixtures/claude-stream).
        let raw = s(v, "tool_use_id");
        let parent = s(v, "parent_tool_use_id");
        let id = if !self.tools.contains_key(raw)
            && !parent.is_empty()
            && raw.strip_prefix(parent).is_some_and(|r| r.starts_with("-heartbeat-"))
        {
            parent
        } else {
            raw
        };
        let Some(name) = self.tools.get(id) else { return vec![] };
        let now = self.now_ms;
        if let Some(&last) = self.progress_at.get(id) {
            if now.saturating_sub(last) < PROGRESS_EVERY_MS {
                return vec![];
            }
        }
        let secs = v
            .get("elapsed_time_seconds")
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite() && *x >= 0.0);
        let Some(secs) = secs else { return vec![] };
        let tool = match s(v, "tool_name") {
            "" => name.clone(),
            n => n.to_string(),
        };
        self.progress_at.insert(id.to_string(), now);
        vec![Emit {
            body: ChatBody::ToolProgress {
                tool_id: id.to_string(),
                tool: cut_chars(&tool, MAX_TOOL_NAME),
                elapsed_ms: (secs * 1000.0).round() as u64,
            },
            agent_path: self.open.get(id).and_then(|o| o.parent.clone()),
        }]
    }

    fn system(&mut self, v: &Value) -> Vec<Emit> {
        match s(v, "subtype") {
            "init" => {
                if let Some(id) = v.get("session_id").and_then(Value::as_str) {
                    self.vendor_session = Some(id.to_string());
                }
                let model = v.get("model").and_then(Value::as_str).map(str::to_owned);
                if model.is_some() && model != self.model {
                    self.model = model;
                }
                self.ready(v)
            }
            "api_retry" => {
                self.retries = self.retries.saturating_add(1);
                // `error` is a string in CLI 2.1.332 ("overloaded"), an object with a `type` in
                // older ones; `error_category` when neither is there.
                let why = v
                    .get("error")
                    .and_then(|e| e.get("type").or(Some(e)))
                    .and_then(Value::as_str)
                    .or_else(|| v.get("error_category").and_then(Value::as_str))
                    .map(|w| one_line(&strip_controls(w), 80))
                    .filter(|w| !w.is_empty())
                    .unwrap_or_else(|| "a temporary error".into());
                let mut r = Map::new();
                let attempt = v
                    .get("attempt")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::from(self.retries));
                r.insert("attempt".into(), json!(attempt));
                if let Some(d) = v.get("retry_delay_ms").and_then(Value::as_u64) {
                    r.insert("delayMs".into(), json!(d));
                }
                if let Some(st) = v.get("error_status").and_then(Value::as_u64) {
                    r.insert("status".into(), json!(st));
                }
                r.insert("error".into(), json!(why));
                if self.retry_log.len() >= MAX_TURN_RETRIES {
                    self.retry_log.remove(0);
                }
                self.retry_log.push(Value::Object(r));
                if self.retries > 1 {
                    return vec![];
                }
                vec![top(ChatBody::Notice {
                    code: "api_retry".into(),
                    text: format!("Retrying after {why}."),
                    native: None,
                })]
            }
            "permission_denied" => {
                self.count_system("permission_denied");
                let id = s(v, "tool_use_id");
                let why = s(v, "message");
                if !id.is_empty() && !why.trim().is_empty() && self.denied_why.len() < 64 {
                    self.denied_why.insert(id.to_string(), one_line(why, 200));
                }
                vec![]
            }
            "compact_boundary" => vec![top(ChatBody::Notice {
                code: "compacted".into(),
                text: "The agent summarised the conversation so far to make room.".into(),
                native: None,
            })],
            "hook_response" if hook_failed(v) => self.hook_failed(v),
            // Hook start and success, status, notifications, task bookkeeping
            // and any subtype not known yet: counted, never shown.
            other => {
                self.count_system(other);
                vec![]
            }
        }
    }

    /// One more `system` line of `subtype` that gives no row.
    fn count_system(&mut self, subtype: &str) {
        let key = cut_chars(&strip_controls(subtype), 64);
        if let Some(n) = self.system_counts.get_mut(&key) {
            *n = n.saturating_add(1);
        } else if self.system_counts.len() < MAX_SYSTEM_COUNTS {
            self.system_counts.insert(key, 1);
        }
    }

    /// A failed `hook_response` → `notice` `hook_failed` naming the hook and
    /// the first line of its error, once per hook per turn (the rest counted).
    fn hook_failed(&mut self, v: &Value) -> Vec<Emit> {
        let clean = |k: &str| cut_chars(strip_controls(s(v, k)).trim(), 80);
        let (event, name) = (clean("hook_event"), clean("hook_name"));
        let key = if name.is_empty() { event.clone() } else { name.clone() };
        if self.hooks_failed.contains(&key) || self.hooks_failed.len() >= 64 {
            self.count_system("hook_response");
            return vec![];
        }
        self.hooks_failed.insert(key.clone());
        let who = match (event.is_empty(), name.is_empty() || name == event) {
            (true, true) => "A hook".to_string(),
            (false, true) => format!("The {event} hook"),
            (true, false) => format!("The hook {name}"),
            (false, false) => format!("The {event} hook {name}"),
        };
        let why = ["stderr", "output", "stdout"]
            .iter()
            .map(|k| strip_controls(s(v, k)).into_owned())
            .find(|t| !t.trim().is_empty())
            .map(|t| one_line(&t, 200));
        let text = match (why, v.get("exit_code").and_then(Value::as_i64)) {
            (Some(w), _) => format!("{who} failed: {w}"),
            (None, Some(c)) if c != 0 => format!("{who} failed (exit {c})."),
            _ => format!("{who} failed."),
        };
        vec![top(ChatBody::Notice {
            code: "hook_failed".into(),
            text,
            native: (!key.is_empty()).then_some(key),
        })]
    }

    /// `system/init` → `agent.ready` (when it differs from the last one) and
    /// a notice for each MCP server that newly failed or needs signing in.
    fn ready(&mut self, v: &Value) -> Vec<Emit> {
        let ready = ready_of(v);
        let mut out = vec![];
        let fp = fingerprint(&serde_json::to_value(&ready).unwrap_or(Value::Null));
        if self.ready.as_deref() != Some(fp.as_str()) {
            self.ready = Some(fp);
            out.push(top(ChatBody::AgentReady(ready.clone())));
        }
        // A server that works again is forgotten, so failing later is told again.
        self.mcp_told.retain(|name, _| {
            ready
                .mcp
                .iter()
                .any(|m| &m.name == name && matches!(m.status.as_str(), "failed" | "needs_auth"))
        });
        for m in &ready.mcp {
            let (code, text) = match m.status.as_str() {
                "failed" => (
                    "mcp_failed",
                    format!("MCP server {} failed to start: its tools are not available in this chat.", m.name),
                ),
                "needs_auth" => (
                    "mcp_needs_auth",
                    format!(
                        "MCP server {} needs signing in: its tools are not available until it is. Open in terminal and use /mcp.",
                        m.name
                    ),
                ),
                _ => continue,
            };
            if self.mcp_told.get(&m.name) == Some(&m.status) {
                continue;
            }
            self.mcp_told.insert(m.name.clone(), m.status.clone());
            out.push(top(ChatBody::Notice {
                code: code.into(),
                text,
                native: Some("system/init".into()),
            }));
        }
        out
    }

    fn stream(&mut self, e: &Value) -> Vec<Emit> {
        match s(e, "type") {
            "message_start" => {
                let m = &e["message"];
                let model = m
                    .get("model")
                    .and_then(Value::as_str)
                    .map(|x| cut_chars(strip_controls(x).trim(), 64))
                    .filter(|x| !x.is_empty())
                    .or_else(|| self.model.clone());
                let mut c = Ctx {
                    model,
                    ..Ctx::default()
                };
                c.read(&m["usage"]);
                // A request with no counts says nothing about the context.
                self.ctx = c.counted().then_some(c);
                self.msg = m.get("id").and_then(Value::as_str).map(str::to_owned);
                self.msg_blocks = 0;
                self.think_start = None;
                self.thought_ms.clear();
                vec![]
            }
            "content_block_start" => {
                match s(&e["content_block"], "type") {
                    "text" => self.msg_blocks += 1,
                    "thinking" | "redacted_thinking" => self.think_start = Some(self.now_ms),
                    _ => {}
                }
                vec![]
            }
            "content_block_stop" => {
                if let Some(start) = self.think_start.take() {
                    if self.thought_ms.len() < 64 {
                        self.thought_ms.push(self.now_ms.saturating_sub(start));
                    }
                }
                vec![]
            }
            "content_block_delta" if s(&e["delta"], "type") == "text_delta" => {
                let Some(msg) = &self.msg else { return vec![] };
                let text = s(&e["delta"], "text");
                if text.is_empty() {
                    return vec![];
                }
                vec![top(ChatBody::MessageDelta {
                    message_id: format!("{msg}:{}", self.msg_blocks.max(1)),
                    text: text.to_string(),
                })]
            }
            "message_delta" => {
                if let Some(c) = &mut self.ctx {
                    c.read(&e["usage"]);
                }
                let mut out = vec![];
                let said = match s(&e["delta"], "stop_reason") {
                    "max_tokens" => Some(("max_tokens", "The agent's reply was cut off at its length limit.")),
                    "refusal" => Some(("refusal", "The model declined to continue.")),
                    _ => None,
                };
                if let Some((code, text)) = said {
                    out.push(top(ChatBody::Notice {
                        code: code.into(),
                        text: text.into(),
                        native: Some("stop_reason".into()),
                    }));
                }
                let due = self
                    .ctx_at
                    .is_none_or(|at| self.now_ms.saturating_sub(at) >= CONTEXT_EVERY_MS);
                if due {
                    out.extend(self.context());
                }
                out
            }
            _ => vec![],
        }
    }

    fn assistant(&mut self, v: &Value, parent: Option<String>, exists: &dyn Fn(&str) -> bool) -> Vec<Emit> {
        let m = &v["message"];
        let msg = s(m, "id").to_string();
        let mut out = vec![];
        let at = |body: ChatBody| Emit {
            body,
            agent_path: parent.clone(),
        };
        for b in m["content"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
            match s(b, "type") {
                "text" => {
                    let text = s(b, "text");
                    if text.trim().is_empty() {
                        continue;
                    }
                    let id = if msg.is_empty() {
                        format!("m{}", self.done_blocks.len() + 1)
                    } else {
                        self.next_done_id(&msg)
                    };
                    out.push(at(ChatBody::MessageDone {
                        message_id: id,
                        text: text.to_string(),
                    }));
                }
                kind @ ("thinking" | "redacted_thinking") => {
                    // The time of this block, when its start and stop were streamed (the
                    // top-level agent's own message only: a helper's arrive whole).
                    let timed = parent.is_none() && !msg.is_empty() && self.msg.as_deref() == Some(msg.as_str());
                    let duration_ms = (timed && !self.thought_ms.is_empty()).then(|| self.thought_ms.remove(0));
                    let text = s(b, "thinking");
                    if kind == "redacted_thinking" {
                        // The vendor hid it: there are no words to show, only that it happened.
                        out.push(at(ChatBody::ThoughtDone {
                            text: String::new(),
                            duration_ms,
                            redacted: true,
                        }));
                    } else if !text.trim().is_empty() {
                        out.push(at(ChatBody::ThoughtDone {
                            text: strip_controls(text).into_owned(),
                            duration_ms,
                            redacted: false,
                        }));
                    }
                }
                "tool_use" => {
                    let id = s(b, "id").to_string();
                    let name = s(b, "name").to_string();
                    let input = b.get("input").cloned().unwrap_or(Value::Null);
                    self.open.insert(
                        id.clone(),
                        OpenTool {
                            input: fingerprint(&input),
                            parent: parent.clone(),
                        },
                    );
                    out.extend(self.tool_use(&id, &name, &input, exists).into_iter().map(&at));
                }
                _ => {}
            }
        }
        out
    }

    fn tool_use(&mut self, id: &str, name: &str, input: &Value, exists: &dyn Fn(&str) -> bool) -> Vec<ChatBody> {
        self.tools.insert(id.to_string(), name.to_string());
        let path = {
            let p = s(input, "file_path");
            if p.is_empty() {
                s(input, "notebook_path")
            } else {
                p
            }
        };
        let created = name == "Write" && !path.is_empty() && !exists(path);
        let facts = tool_facts(name, input, created);
        let mut locations = vec![];
        if !path.is_empty() {
            locations.push(Location {
                path: path.to_string(),
                line: input.get("offset").and_then(Value::as_u64),
            });
        }
        let mut out = vec![ChatBody::ToolStarted {
            tool_id: id.to_string(),
            kind: facts.kind.into(),
            title: facts.title,
            input: cut_input(input, 0),
            locations,
            name: Some(facts.name).filter(|n| !n.is_empty()),
            server: facts.server,
            subject: facts.subject,
            variant: facts.variant.map(str::to_owned),
        }];
        let diff = match name {
            "Edit" => Some((s(input, "old_string").to_string(), s(input, "new_string").to_string())),
            "MultiEdit" => {
                let edits = input["edits"].as_array().cloned().unwrap_or_default();
                let old = edits
                    .iter()
                    .map(|e| s(e, "old_string"))
                    .collect::<Vec<_>>()
                    .join("\n…\n");
                let new = edits
                    .iter()
                    .map(|e| s(e, "new_string"))
                    .collect::<Vec<_>>()
                    .join("\n…\n");
                Some((old, new))
            }
            "Write" => Some((String::new(), s(input, "content").to_string())),
            _ => None,
        };
        if let (Some((old, new)), false) = (diff, path.is_empty()) {
            out.push(ChatBody::ToolUpdated {
                tool_id: id.to_string(),
                status: "in_progress".into(),
                output: None,
                diff: Some(Diff {
                    path: path.to_string(),
                    old_text: cut(&old, 64 * 1024),
                    new_text: cut(&new, 64 * 1024),
                    // Claude's edit tools give the old and new text, not where in the file.
                    line: None,
                }),
            });
            self.edits.insert(id.to_string(), (path.to_string(), !created));
        }
        if name == "TodoWrite" {
            let entries = input["todos"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .take(100)
                .map(|t| PlanEntry {
                    text: cut(
                        if s(t, "content").is_empty() {
                            s(t, "activeForm")
                        } else {
                            s(t, "content")
                        },
                        500,
                    ),
                    status: match s(t, "status") {
                        "completed" => "done",
                        "in_progress" => "in_progress",
                        _ => "pending",
                    }
                    .into(),
                })
                .collect();
            out.push(ChatBody::PlanUpdated { entries });
        }
        out
    }

    /// A person or a rule said no to a call (`native` is the hook payload
    /// that asked: `tool_name`, `tool_input` and, where the CLI sends it,
    /// `tool_use_id`). The call's result, when it arrives as an error, is
    /// then `denied` and not `failed`: see [`TState::take_denial`].
    pub fn deny(&mut self, native: &Value) {
        let name = s(native, "tool_name");
        if name.is_empty() || self.denials.len() >= 64 {
            return;
        }
        self.denials.push(Denial {
            tool_id: Some(s(native, "tool_use_id").to_string()).filter(|i| !i.is_empty()),
            name: name.to_string(),
            input: fingerprint(native.get("tool_input").unwrap_or(&Value::Null)),
        });
    }

    /// Whether the call `id` (just closed, with this name and input) is one
    /// that was refused. By the id the hook named, when it named one.
    /// Otherwise by what the stream itself says about the call: its tool and
    /// its exact input, and only while no other open call has the same (two
    /// identical calls in flight cannot be told apart, so neither is called
    /// denied: it stays `failed`, as before).
    fn take_denial(&mut self, id: &str, name: &str, input: Option<&str>) -> bool {
        if self.denials.is_empty() {
            return false;
        }
        let by = self.take_denial_by(id, name, input);
        // Which rule tied a refusal to its call, with a real CLI (no values).
        crate::log!("chat denial: matched={by} pending={}", self.denials.len());
        by != "none"
    }

    /// `"id"`, `"input"` or `"none"`: how [`Self::take_denial`] found the call.
    fn take_denial_by(&mut self, id: &str, name: &str, input: Option<&str>) -> &'static str {
        if let Some(i) = self.denials.iter().position(|d| d.tool_id.as_deref() == Some(id)) {
            self.denials.remove(i);
            return "id";
        }
        let Some(input) = input else { return "none" };
        let Some(i) = self
            .denials
            .iter()
            .position(|d| d.tool_id.is_none() && d.name == name && d.input == input)
        else {
            return "none";
        };
        let twin = self
            .open
            .iter()
            .any(|(other, o)| o.input == input && self.tools.get(other).map(String::as_str) == Some(name));
        if twin {
            return "none";
        }
        self.denials.remove(i);
        "input"
    }

    /// The calls still open, closed as `cancelled`: their turn was
    /// interrupted before they gave a result.
    pub fn cancel_open(&mut self) -> Vec<Emit> {
        let open = std::mem::take(&mut self.open);
        self.edits.clear();
        std::mem::take(&mut self.tools)
            .into_keys()
            .map(|id| Emit {
                agent_path: open.get(&id).and_then(|o| o.parent.clone()),
                body: ChatBody::ToolDone {
                    tool_id: id,
                    status: "cancelled".into(),
                    summary: None,
                    output: None,
                    exit_code: None,
                    duration_ms: None,
                    output_bytes: None,
                    output_kept: None,
                    attachments: vec![],
                    result_count: None,
                },
            })
            .collect()
    }

    fn user(&mut self, v: &Value, parent: Option<String>) -> Vec<Emit> {
        let mut out = vec![];
        let blocks = v["message"]["content"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        // The CLI's structured twin of the result (one per line): trusted only when the line has one result.
        let one = blocks.iter().filter(|b| s(b, "type") == "tool_result").count() == 1;
        let structured = v.get("tool_use_result").filter(|r| one && r.is_object());
        for b in blocks {
            if s(b, "type") != "tool_result" {
                continue;
            }
            let id = s(b, "tool_use_id").to_string();
            let name = self.tools.remove(&id).unwrap_or_default();
            let open = self.open.remove(&id);
            self.progress_at.remove(&id);
            let kind = tool_facts(&name, &Value::Null, false).kind;
            let raw = result_text(&b["content"]);
            // Control sequences go before anything is cut or masked (docs/design/chat-tools.md §15).
            let text = strip_controls(&raw);
            let failed = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            let denied = failed && self.take_denial(&id, &name, open.as_ref().map(|o| o.input.as_str()));
            let status = if denied {
                "denied"
            } else if failed {
                "failed"
            } else {
                "completed"
            };
            let summary = failed.then(|| one_line(&text, 120)).filter(|t| !t.is_empty());
            let edit = self.edits.remove(&id);
            let (output, kept) = if text.len() <= MAX_TOOL_OUTPUT {
                (text.to_string(), None)
            } else if keeps_head(kind) {
                (cut(&text, MAX_TOOL_OUTPUT), Some("head"))
            } else {
                (tail(&text, MAX_TOOL_OUTPUT), Some("tail"))
            };
            out.push(Emit {
                body: ChatBody::ToolDone {
                    tool_id: id.clone(),
                    status: status.into(),
                    summary,
                    output: Some(output).filter(|t| !t.is_empty()),
                    exit_code: (failed && !denied && name == "Bash")
                        .then(|| exit_code(&text))
                        .flatten(),
                    duration_ms: structured.and_then(|r| r.get("durationMs")).and_then(Value::as_u64),
                    output_bytes: Some(raw.len() as u64).filter(|n| *n > 0),
                    output_kept: kept.map(str::to_owned),
                    attachments: result_attachments(&b["content"]),
                    result_count: structured.and_then(|r| result_count(&name, r)),
                },
                agent_path: parent.clone(),
            });
            if let (Some((path, existed)), false) = (edit, failed) {
                // The tool's own words win over our look before it ran (it may have run already).
                let lower = text.to_ascii_lowercase();
                let created = if lower.contains("created") {
                    true
                } else if lower.contains("updated") || lower.contains("modified") || lower.contains("edited") {
                    false
                } else {
                    !existed
                };
                out.push(Emit {
                    body: ChatBody::FilesChanged {
                        files: vec![FileChange {
                            path,
                            change: if created { "created" } else { "modified" }.into(),
                            source: "tool".into(),
                            tool_id: Some(id),
                        }],
                    },
                    agent_path: parent.clone(),
                });
            }
        }
        out
    }

    fn result(&mut self, v: &Value) -> Vec<Emit> {
        let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
        let sub = s(v, "subtype");
        let status = if self.interrupting {
            "interrupted"
        } else if is_error || sub.starts_with("error") {
            "failed"
        } else {
            "completed"
        };
        self.interrupting = false;
        // A call with no result when its turn was interrupted did not finish: say so, before
        // the turn's own end (every other end of a turn leaves an open call as it was).
        let mut out = if status == "interrupted" {
            self.cancel_open()
        } else {
            vec![]
        };
        // Each model's context window, then the turn's last reading (always sent).
        if let Some(mu) = v.get("modelUsage").and_then(Value::as_object) {
            for (model, u) in mu.iter().take(16) {
                if let Some(w) = u.get("contextWindow").and_then(Value::as_u64).filter(|w| *w > 0) {
                    if self.windows.len() < 16 || self.windows.contains_key(model) {
                        self.windows.insert(cut_chars(model, 64), w);
                    }
                }
            }
        }
        out.extend(self.context());
        self.tools.clear();
        self.open.clear();
        self.denials.clear();
        self.edits.clear();
        let retries = std::mem::take(&mut self.retries);
        let retry_log = std::mem::take(&mut self.retry_log);
        let system_counts = std::mem::take(&mut self.system_counts);
        self.hooks_failed.clear();
        self.msg = None;
        self.think_start = None;
        self.thought_ms.clear();
        let denied_why = std::mem::take(&mut self.denied_why);
        let mut usage = Map::new();
        let u = &v["usage"];
        for (k, out) in [
            ("input_tokens", "inputTokens"),
            ("output_tokens", "outputTokens"),
            ("cache_read_input_tokens", "cacheReadTokens"),
            ("cache_creation_input_tokens", "cacheWriteTokens"),
        ] {
            if let Some(n) = u.get(k).and_then(Value::as_u64) {
                usage.insert(out.into(), json!(n));
            }
        }
        if let Some(c) = v.get("total_cost_usd").and_then(Value::as_f64) {
            usage.insert("costUsd".into(), json!(c));
        }
        if let Some(d) = v.get("duration_ms").and_then(Value::as_u64) {
            usage.insert("durationMs".into(), json!(d));
        }
        usage.extend(turn_usage_more(v, &denied_why));
        if retries > 0 {
            usage.insert("retryCount".into(), json!(retries));
            usage.insert("retries".into(), Value::Array(retry_log));
        }
        if !system_counts.is_empty() {
            usage.insert("systemCounts".into(), json!(system_counts));
        }
        // Words for people, never the CLI's own codes: its message (`result`, else the first
        // of `errors`), or a sentence for the kind of failure.
        let error = (status == "failed").then(|| {
            let r = s(v, "result");
            let first = v["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .find(|e| !e.trim().is_empty());
            match (r.is_empty(), first) {
                (false, _) => one_line(r, 200),
                (true, Some(e)) => one_line(e, 200),
                (true, None) => failure_words(sub).to_string(),
            }
        });
        out.push(top(ChatBody::TurnDone {
            status: status.into(),
            error: error.map(|e| strip_controls(&e).into_owned()),
            usage: (!usage.is_empty()).then_some(Value::Object(usage)),
        }));
        out
    }
}

/// The `agent.ready` a Claude `system/init` line describes. Only what the
/// line holds is filled; lists are cut to [`MAX_READY_LIST`] and names to
/// [`MAX_TOOL_NAME`]. An MCP status is lower case with `_` (`needs-auth` →
/// `needs_auth`).
pub fn ready_of(v: &Value) -> AgentReady {
    let text = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| cut_chars(t, 4096))
    };
    let name = |t: &str| cut_chars(&strip_controls(t.trim()), MAX_TOOL_NAME);
    // A list's entries are strings or objects with a `name`.
    let names = |k: &str| {
        v.get(k).and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(|e| e.as_str().or_else(|| e.get("name").and_then(Value::as_str)))
                .filter(|n| !n.trim().is_empty())
                .take(MAX_READY_LIST)
                .map(name)
                .collect::<Vec<_>>()
        })
    };
    let mcp = v
        .get("mcp_servers")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let n = m.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty())?;
                    let st = m.get("status").and_then(Value::as_str).unwrap_or("unknown");
                    Some(McpServerState {
                        name: name(n),
                        status: cut_chars(&st.trim().to_ascii_lowercase().replace(['-', ' '], "_"), 32),
                    })
                })
                .take(MAX_READY_LIST)
                .collect()
        })
        .unwrap_or_default();
    AgentReady {
        version: text("claude_code_version").map(|t| cut_chars(&t, 64)),
        model: text("model"),
        permission_mode: text("permissionMode").map(|t| cut_chars(&t, 64)),
        cwd: text("cwd"),
        key_source: text("apiKeySource").map(|t| cut_chars(&t, 64)),
        mcp,
        tools_count: v.get("tools").and_then(Value::as_array).map(|a| a.len() as u64),
        agents: names("agents"),
        plugins: names("plugins"),
    }
}

/// The rest of `turn.done`'s usage from a Claude `result` line (docs/protocol.md
/// "`turn.done` usage"): per model, cache writes by lifetime, turns, API time, stop
/// reason and refused calls. A field the line lacks (or has with the wrong type) is
/// left out, never made up.
fn turn_usage_more(v: &Value, denied_why: &BTreeMap<String, String>) -> Map<String, Value> {
    let mut out = Map::new();
    // `modelUsage` adds up the whole session; the newer `model_usage_since_last_result`
    // is this turn's alone, so it wins when the CLI sends it.
    let per_model = v
        .get("model_usage_since_last_result")
        .and_then(Value::as_object)
        .or_else(|| v.get("modelUsage").and_then(Value::as_object));
    if let Some(m) = per_model {
        let mut models = Map::new();
        for (name, u) in m.iter().take(16) {
            let mut one = Map::new();
            for (k, to) in [
                ("inputTokens", "inputTokens"),
                ("outputTokens", "outputTokens"),
                ("cacheReadInputTokens", "cacheReadTokens"),
                ("cacheCreationInputTokens", "cacheWriteTokens"),
            ] {
                if let Some(n) = u.get(k).and_then(Value::as_u64) {
                    one.insert(to.into(), json!(n));
                }
            }
            if let Some(c) = u.get("costUSD").and_then(Value::as_f64) {
                one.insert("costUsd".into(), json!(c));
            }
            if !one.is_empty() && !name.is_empty() {
                models.insert(cut(name, 64), Value::Object(one));
            }
        }
        if !models.is_empty() {
            out.insert("models".into(), Value::Object(models));
        }
    }
    let cc = &v["usage"]["cache_creation"];
    for (k, to) in [
        ("ephemeral_5m_input_tokens", "cacheWrite5mTokens"),
        ("ephemeral_1h_input_tokens", "cacheWrite1hTokens"),
    ] {
        if let Some(n) = cc.get(k).and_then(Value::as_u64) {
            out.insert(to.into(), json!(n));
        }
    }
    if let Some(n) = v.get("num_turns").and_then(Value::as_u64) {
        out.insert("numTurns".into(), json!(n));
    }
    if let Some(n) = v.get("duration_api_ms").and_then(Value::as_u64) {
        out.insert("durationApiMs".into(), json!(n));
    }
    if let Some(r) = v.get("stop_reason").and_then(Value::as_str).filter(|r| !r.is_empty()) {
        out.insert("stopReason".into(), json!(strip_controls(&cut(r, 64)).into_owned()));
    }
    if let Some(list) = v.get("permission_denials").and_then(Value::as_array) {
        // Never `tool_input`: it can hold a whole file.
        let denials: Vec<Value> = list
            .iter()
            .filter_map(|d| {
                let tool = d.get("tool_name").and_then(Value::as_str).filter(|t| !t.is_empty())?;
                let mut one = Map::new();
                one.insert("tool".into(), json!(strip_controls(&cut(tool, 64)).into_owned()));
                if let Some(id) = d.get("tool_use_id").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    one.insert("toolId".into(), json!(cut(id, 128)));
                    if let Some(why) = denied_why.get(id) {
                        one.insert("reason".into(), json!(strip_controls(why).into_owned()));
                    }
                }
                Some(Value::Object(one))
            })
            .take(50)
            .collect();
        if !denials.is_empty() {
            out.insert("permissionDenials".into(), Value::Array(denials));
        }
    }
    out
}

/// A `hook_response` line reports a failure: `outcome` "error", or a non-zero `exit_code`.
fn hook_failed(v: &Value) -> bool {
    s(v, "outcome") == "error" || v.get("exit_code").and_then(Value::as_i64).is_some_and(|c| c != 0)
}

/// A sentence for a turn that failed with CLI result `subtype` and no message of its own.
pub fn failure_words(subtype: &str) -> &'static str {
    match subtype {
        "error_max_turns" => "The agent reached its turn limit.",
        "error_max_budget_usd" => "The agent reached its spending limit.",
        "error_during_execution" => "The agent hit an error while working.",
        _ => "The agent's turn failed.",
    }
}

// ── user input ───────────────────────────────────────────────────────────

/// The stdin line for one user message (stream-json input).
pub fn user_line(text: &str, vendor_session: Option<&str>) -> Vec<u8> {
    let mut v = json!({
        "type": "user",
        "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
        "parent_tool_use_id": null,
    });
    if let Some(id) = vendor_session {
        v["session_id"] = json!(id);
    }
    let mut b = serde_json::to_vec(&v).unwrap_or_default();
    b.push(b'\n');
    b
}

// ── risk (D-22 classes) ──────────────────────────────────────────────────

/// High-risk actions get Allow once / Deny only and a fresh step-up.
/// Returns the reason in plain words, or None for normal risk.
pub fn risk(tool: &str, input: &Value, cwd: &str) -> Option<&'static str> {
    crate::risk::classify(tool, input, cwd).map(|r| r.why)
}

/// The class of a high-risk action (needs RISK_CLASSES), or None for normal risk.
pub fn risk_class(tool: &str, input: &Value, cwd: &str) -> Option<String> {
    crate::risk::classify(tool, input, cwd).map(|r| r.class.to_string())
}

// ── needs-you items from held hooks ──────────────────────────────────────

/// The needs-you item for a held hook payload, or None when this hook is
/// not one a chat holds. `id` and `expires_at` come from the host.
pub fn needs_item(native: &Value, id: &str, expires_at: &str, cwd: &str) -> Option<NeedsItem> {
    let event = s(native, "hook_event_name");
    let tool = s(native, "tool_name");
    let input = native.get("tool_input").cloned().unwrap_or(Value::Null);
    let base = |kind: &str, risk: &str, options: &[&str], title: String| NeedsItem {
        id: id.to_string(),
        kind: kind.into(),
        risk: risk.into(),
        options: options.iter().map(|o| o.to_string()).collect(),
        title,
        tool: Some(tool.to_string()).filter(|t| !t.is_empty()),
        input: None,
        why: None,
        risk_class: None,
        questions: vec![],
        markdown: None,
        expires_at: expires_at.to_string(),
    };
    match (event, tool) {
        ("PreToolUse", "AskUserQuestion") => {
            let questions: Vec<Question> = input["questions"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .take(4)
                .map(|q| Question {
                    text: cut(s(q, "question"), 2000),
                    header: cut(s(q, "header"), 40),
                    multi: q.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
                    options: q["options"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                        .iter()
                        .take(8)
                        .map(|o| QuestionOption {
                            label: cut(s(o, "label"), 200),
                            description: cut(s(o, "description"), 1000),
                            preview: o.get("preview").and_then(Value::as_str).map(|p| cut(p, 8192)),
                        })
                        .collect(),
                })
                .collect();
            if questions.is_empty() {
                return None;
            }
            let n = questions.len();
            let mut it = base(
                "question",
                "normal",
                &["answers", "deny"],
                if n == 1 {
                    "Answer a question".into()
                } else {
                    format!("Answer {n} questions")
                },
            );
            it.questions = questions;
            Some(it)
        }
        ("PermissionRequest", "ExitPlanMode") => {
            let mut it = base(
                "plan",
                "normal",
                &["approve_plan", "keep_planning"],
                "Approve the plan".into(),
            );
            it.markdown = Some(cut(s(&input, "plan"), 128 * 1024));
            Some(it)
        }
        ("PermissionRequest", _) if !tool.is_empty() => {
            let why = risk(tool, &input, cwd);
            let suggestions = native
                .get("permission_suggestions")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let options: &[&str] = match (why, suggestions) {
                (Some(_), _) => &["allow_once", "deny"],
                (None, true) => &["allow_once", "allow_session", "deny"],
                (None, false) => &["allow_once", "deny"],
            };
            let (_, title) = tool_kind_title(tool, &input);
            let title = match tool {
                "Bash" => format!("Run `{}`", one_line(s(&input, "command"), 80)),
                "Edit" | "MultiEdit" | "NotebookEdit" => format!("Edit `{}`", s(&input, "file_path")),
                "Write" => format!("Write `{}`", s(&input, "file_path")),
                "Read" => format!("Read `{}`", s(&input, "file_path")),
                _ => title,
            };
            let mut it = base(
                "permission",
                if why.is_some() { "high" } else { "normal" },
                options,
                title,
            );
            it.input = Some(cut_input(&input, 0));
            it.why = why.map(str::to_owned);
            it.risk_class = risk_class(tool, &input, cwd);
            Some(it)
        }
        _ => None,
    }
}

/// A person's answer (`chat.respond` `response`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Response {
    pub kind: String,
    #[serde(default)]
    pub message: Option<String>,
    /// Question text (or its index, "0".."3") → the chosen label, the
    /// labels (multi-select), or free text ("Other…").
    #[serde(default)]
    pub answers: Option<Map<String, Value>>,
}

/// The hook's stdout for an answer to `item` (whose held payload was
/// `native`), or the reason the answer does not fit the item.
pub fn reply(item: &NeedsItem, native: &Value, r: &Response) -> Result<Value, (&'static str, String)> {
    if !item.options.contains(&r.kind) {
        return Err((
            "invalid_response",
            format!("{} is not an answer to this item ({})", r.kind, item.options.join(", ")),
        ));
    }
    let msg = r
        .message
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| cut(m, 4000));
    let permission = |decision: Value| json!({ "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision } });
    match r.kind.as_str() {
        "allow_once" | "approve_plan" => Ok(permission(json!({ "behavior": "allow" }))),
        "allow_session" => {
            // The CLI's own suggestions, scoped to this session only (never a saved rule).
            let rules: Vec<Value> = native["permission_suggestions"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|mut sug| {
                    if let Some(o) = sug.as_object_mut() {
                        o.insert("destination".into(), json!("session"));
                    }
                    sug
                })
                .collect();
            Ok(permission(json!({ "behavior": "allow", "updatedPermissions": rules })))
        }
        "deny" if item.kind == "question" => Ok(json!({ "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": msg.unwrap_or_else(|| "The user skipped the question.".into()),
        }})),
        "deny" => Ok(permission(
            json!({ "behavior": "deny", "message": msg.unwrap_or_else(|| "The user denied this.".into()) }),
        )),
        "keep_planning" => Ok(permission(json!({
            "behavior": "deny",
            "message": match msg { Some(m) => format!("Keep planning: {m}"), None => "Keep planning; the user did not approve the plan yet.".into() },
        }))),
        "answers" => {
            let given = r.answers.clone().unwrap_or_default();
            let questions = native["tool_input"]["questions"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let mut answers = Map::new();
            for (i, q) in item.questions.iter().enumerate() {
                let raw_text = questions
                    .get(i)
                    .map(|x| s(x, "question").to_string())
                    .unwrap_or_else(|| q.text.clone());
                let a = given.get(&q.text).or_else(|| given.get(&i.to_string()));
                let value = match a {
                    Some(Value::String(t)) if !t.trim().is_empty() => cut(t.trim(), 2000),
                    Some(Value::Array(list)) if q.multi && !list.is_empty() => list
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|t| cut(t.trim(), 2000))
                        .filter(|t| !t.is_empty())
                        .collect::<Vec<_>>()
                        .join(", "),
                    _ => return Err(("invalid_response", format!("question {} has no answer", i + 1))),
                };
                if value.is_empty() {
                    return Err(("invalid_response", format!("question {} has no answer", i + 1)));
                }
                answers.insert(raw_text, Value::String(value));
            }
            let mut updated = native["tool_input"].clone();
            if !updated.is_object() {
                updated = json!({});
            }
            updated["answers"] = Value::Object(answers);
            Ok(json!({ "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "updatedInput": updated,
            }}))
        }
        k => Err(("invalid_response", format!("unknown answer {k}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no(_: &str) -> bool {
        false
    }

    /// proof:agent-events/system-other
    #[test]
    fn failed_hook_gives_one_notice_per_turn_and_other_system_lines_are_counted() {
        let mut t = TState::default();
        let started =
            json!({"type":"system","subtype":"hook_started","hook_name":"PostToolUse:Bash","hook_event":"PostToolUse"});
        // As the real CLI wrote it (fixtures/claude-stream/session.ndjson), plus a second line.
        let failed = json!({"type":"system","subtype":"hook_response","hook_name":"PostToolUse:Bash","hook_event":"PostToolUse",
            "output":"fixture hook: lint failed\nsecond line\n","stdout":"","stderr":"\n\x1b[31mfixture hook: lint failed\nsecond line\n","exit_code":1,"outcome":"error"});
        let ok = json!({"type":"system","subtype":"hook_response","hook_name":"Stop","hook_event":"Stop","output":"","exit_code":0,"outcome":"success"});
        assert!(t.line(&started, &no).is_empty());
        let out = t.line(&failed, &no);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].body,
            ChatBody::Notice {
                code: "hook_failed".into(),
                text: "The PostToolUse hook PostToolUse:Bash failed: fixture hook: lint failed…".into(),
                native: Some("PostToolUse:Bash".into()),
            }
        );
        // The same hook failing again this turn is counted, not shown again.
        assert!(t.line(&failed, &no).is_empty());
        assert!(t.line(&ok, &no).is_empty());
        for sub in [
            "status",
            "notification",
            "task_started",
            "task_progress",
            "commands_changed",
            "brand_new_subtype",
        ] {
            assert!(t.line(&json!({"type":"system","subtype":sub}), &no).is_empty(), "{sub}");
        }
        assert_eq!(t.unknown, 0);
        // A non-zero exit with no words still names the hook; a name equal to its event is said once.
        let bare =
            json!({"type":"system","subtype":"hook_response","hook_name":"Stop","hook_event":"Stop","exit_code":2});
        match &t.line(&bare, &no)[0].body {
            ChatBody::Notice { text, .. } => assert_eq!(text, "The Stop hook failed (exit 2)."),
            b => panic!("{b:?}"),
        }
        // turn.done carries the counts; a new turn shows the first failure again.
        let done = t.line(&json!({"type":"result","subtype":"success"}), &no);
        let usage = match &done.last().unwrap().body {
            ChatBody::TurnDone { usage, .. } => usage.clone().unwrap(),
            b => panic!("{b:?}"),
        };
        assert_eq!(
            usage["systemCounts"],
            json!({"hook_started":1,"hook_response":2,"status":1,"notification":1,"task_started":1,
                   "task_progress":1,"commands_changed":1,"brand_new_subtype":1})
        );
        assert_eq!(t.line(&failed, &no).len(), 1);
        let done = t.line(&json!({"type":"result","subtype":"success"}), &no);
        match &done.last().unwrap().body {
            ChatBody::TurnDone { usage, .. } => {
                assert!(usage.as_ref().is_none_or(|u| u.get("systemCounts").is_none()))
            }
            b => panic!("{b:?}"),
        }
        // At most MAX_SYSTEM_COUNTS subtypes.
        for i in 0..40 {
            t.line(&json!({"type":"system","subtype":format!("s{i}")}), &no);
        }
        assert_eq!(t.system_counts.len(), MAX_SYSTEM_COUNTS);
    }

    #[test]
    fn text_deltas_and_done_share_ids() {
        let mut t = TState::default();
        let init = t.line(
            &json!({"type":"system","subtype":"init","session_id":"S","model":"opus"}),
            &no,
        );
        assert_eq!(init.len(), 1);
        assert_eq!(init[0].body.kind(), "agent.ready");
        assert_eq!(t.vendor_session.as_deref(), Some("S"));
        t.line(
            &json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"msg1"}}}),
            &no,
        );
        t.line(&json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text"}}}), &no);
        let d = t.line(&json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hel"}}}), &no);
        assert_eq!(
            d[0].body,
            ChatBody::MessageDelta {
                message_id: "msg1:1".into(),
                text: "Hel".into()
            }
        );
        let done = t.line(
            &json!({"type":"assistant","message":{"id":"msg1","content":[{"type":"text","text":"Hello"}]}}),
            &no,
        );
        assert_eq!(
            done[0].body,
            ChatBody::MessageDone {
                message_id: "msg1:1".into(),
                text: "Hello".into()
            }
        );
    }

    /// A Claude Code 2.1 `system/init`, as the CLI writes it.
    fn init_line(mcp: Value) -> Value {
        json!({"type":"system","subtype":"init","cwd":"/home/u/shop","session_id":"S",
            "tools":["Task","Bash","Read","mcp__tracker__create_issue"],"mcp_servers":mcp,
            "model":"claude-opus-4-5","permissionMode":"default","slash_commands":["compact"],
            "apiKeySource":"none","claude_code_version":"2.1.3","output_style":"default",
            "agents":["general-purpose","Explore"],"skills":[],
            "plugins":[{"name":"cortex","path":"/home/u/.claude/plugins/cortex"}],"uuid":"u1"})
    }

    fn notices(e: &[Emit]) -> Vec<(String, String)> {
        e.iter()
            .filter_map(|e| match &e.body {
                ChatBody::Notice { code, text, .. } => Some((code.clone(), text.clone())),
                _ => None,
            })
            .collect()
    }

    /// Plan agent-events, item ready: `system/init` says what the CLI runs
    /// with, and an MCP server that failed or needs signing in is told to
    /// the person once, not at every restart of the CLI.
    #[test]
    fn init_gives_agent_ready_and_mcp_notices_proof_agent_events_ready() {
        let mut t = TState::default();
        let mcp = json!([{"name":"tracker","status":"connected"},{"name":"cortex","status":"failed"},
            {"name":"claude.ai Gmail","status":"needs-auth"},{"name":"docs","status":"pending"}]);
        let e = t.line(&init_line(mcp.clone()), &no);
        let ChatBody::AgentReady(r) = &e[0].body else {
            panic!("{e:?}")
        };
        assert_eq!(
            serde_json::to_value(r).unwrap(),
            json!({"version":"2.1.3","model":"claude-opus-4-5","permissionMode":"default","cwd":"/home/u/shop",
                "keySource":"none","toolsCount":4,"agents":["general-purpose","Explore"],"plugins":["cortex"],
                "mcp":[{"name":"tracker","status":"connected"},{"name":"cortex","status":"failed"},
                    {"name":"claude.ai Gmail","status":"needs_auth"},{"name":"docs","status":"pending"}]})
        );
        let n = notices(&e);
        assert_eq!(n.len(), 2, "{n:?}");
        assert_eq!(n[0].0, "mcp_failed");
        assert!(n[0].1.contains("cortex"), "{}", n[0].1);
        assert_eq!(n[1].0, "mcp_needs_auth");
        assert!(n[1].1.contains("claude.ai Gmail"), "{}", n[1].1);
        assert_eq!(t.model.as_deref(), Some("claude-opus-4-5"));

        // The CLI restarts (next turn, a resume) and reports the same: nothing new.
        assert!(t.line(&init_line(mcp), &no).is_empty());
        // The state is saved with the chat: a runner restart does not repeat them either.
        let mut back: TState = serde_json::from_value(serde_json::to_value(&t).unwrap()).unwrap();
        // cortex works again, Gmail still needs signing in: a new ready, no notice.
        let fixed = json!([{"name":"tracker","status":"connected"},{"name":"cortex","status":"connected"},
            {"name":"claude.ai Gmail","status":"needs-auth"}]);
        let e = back.line(&init_line(fixed.clone()), &no);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].body.kind(), "agent.ready");
        // cortex fails again later: told again.
        let again = json!([{"name":"cortex","status":"failed"},{"name":"claude.ai Gmail","status":"needs-auth"}]);
        let n = notices(&back.line(&init_line(again), &no));
        assert_eq!(n.iter().map(|n| n.0.as_str()).collect::<Vec<_>>(), ["mcp_failed"]);
    }

    /// Fields are optional: a bare init (or another CLI's) fills what it has,
    /// junk is read past, and lists stay bounded.
    #[test]
    fn a_sparse_or_odd_init_still_gives_a_bounded_ready() {
        let r = ready_of(&json!({"type":"system","subtype":"init","session_id":"S"}));
        assert_eq!(r, AgentReady::default());
        assert_eq!(serde_json::to_value(&r).unwrap(), json!({}));
        let many: Vec<Value> = (0..500)
            .map(|i| json!({"name":format!("s{i}"),"status":"connected"}))
            .collect();
        let r = ready_of(&json!({"mcp_servers":many,"tools":"not a list","model":"  ",
            "agents":[1,{"name":"x"},"y\u{1b}[31m"],"plugins":[]}));
        assert_eq!(r.mcp.len(), MAX_READY_LIST);
        assert_eq!(r.tools_count, None);
        assert_eq!(r.model, None);
        assert_eq!(r.agents, Some(vec!["x".to_string(), "y".to_string()]));
        assert_eq!(r.plugins, Some(vec![]));
        let r = ready_of(&json!({"mcp_servers":[{"status":"failed"},{"name":"a"}]}));
        assert_eq!(
            r.mcp,
            vec![McpServerState {
                name: "a".into(),
                status: "unknown".into()
            }]
        );
    }

    /// Owner bug 2026-10-26: a newer CLI's heartbeat and summary lines showed
    /// "The agent did something this version of tmuxedo can't show".
    #[test]
    fn newer_cli_lines_are_known() {
        let mut t = TState::default();
        for v in [
            json!({"type":"tool_progress","tool_use_id":"t1","tool_name":"Bash","elapsed_time_seconds":12,"heartbeat":true,"session_id":"S","uuid":"u1"}),
            json!({"type":"tool_use_summary","summary":"Ran 3 commands","preceding_tool_use_ids":["t1"]}),
            json!({"type":"prompt_suggestion","suggestion":"Run the tests","uuid":"u2","session_id":"S"}),
            json!({"type":"control_cancel_request","request_id":"r1"}),
            json!({"type":"control_request_progress","request_id":"r1"}),
            json!({"type":"auth_status","isAuthenticating":true,"output":[],"uuid":"u3","session_id":"S"}),
        ] {
            assert!(t.line(&v, &no).is_empty(), "{v}");
        }
        assert_eq!(t.unknown, 0);
        let e = t.line(
            &json!({"type":"auth_status","isAuthenticating":false,"output":[],"error":"token expired","uuid":"u4","session_id":"S"}),
            &no,
        );
        let n = started(&e);
        assert_eq!(n["code"], "auth_error");
        assert!(n["text"].as_str().unwrap().contains("token expired"));
        // A type nobody knows still says so.
        let e = t.line(&json!({"type":"brand_new_event"}), &no);
        assert_eq!(started(&e)["code"], "unknown_event");
    }

    /// `rate_limit_event` → `agent.limits`: windows merge into one set, a
    /// repeat says nothing, a change sends the whole set again, and the set
    /// survives a save and load of the state.
    #[test]
    fn rate_limits_become_the_chats_limits() {
        // proof:agent-events/limits
        let mut t = TState::default();
        let rl = |ty: &str, u: f64, at: u64, st: &str| {
            json!({"type":"rate_limit_event","rate_limit_info":{"status":st,"unifiedRateLimitFallbackAvailable":false,
                "resetsAt":at,"rateLimitType":ty,"utilization":u,"isUsingOverage":false},"uuid":"u","session_id":"S"})
        };
        let e = t.line(&rl("five_hour", 0.25, 1_795_000_000, "allowed"), &no);
        assert_eq!(e.len(), 1);
        assert_eq!(
            serde_json::to_value(&e[0].body).unwrap(),
            json!({"type":"agent.limits","source":"agent","windows":{
                "five_hour":{"usedPct":25.0,"resetsAt":1_795_000_000_000u64,"status":"allowed"}}})
        );
        assert!(
            t.line(&rl("five_hour", 0.25, 1_795_000_000, "allowed"), &no).is_empty(),
            "a repeat is quiet"
        );
        let e = t.line(&rl("seven_day", 0.875, 1_795_400_000, "allowed_warning"), &no);
        let v = serde_json::to_value(&e[0].body).unwrap();
        assert_eq!(v["windows"]["five_hour"]["usedPct"], 25.0, "the set travels whole");
        assert_eq!(v["windows"]["seven_day"]["usedPct"], 87.5);
        assert_eq!(v["windows"]["seven_day"]["status"], "allowed_warning");
        // unifiedWindows, when there, is read instead: several windows in one line.
        let e = t.line(
            &json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.9,
                "unifiedWindows":{"five_hour":{"utilization":0.5,"resetsAt":1_795_000_000,"status":"allowed"},
                    "seven_day_opus":{"utilization":0.125,"resetsAt":1_795_400_000}}}}),
            &no,
        );
        let v = serde_json::to_value(&e[0].body).unwrap();
        assert_eq!(v["windows"]["five_hour"]["usedPct"], 50.0);
        assert_eq!(v["windows"]["seven_day_opus"]["usedPct"], 12.5);
        assert!(v["windows"]["seven_day_opus"].get("status").is_none());
        assert_eq!(v["windows"]["seven_day"]["usedPct"], 87.5);
        // A line with only a status keeps the rest; one without an info, or a window name, is nothing.
        let e = t.line(
            &json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"five_hour"}}),
            &no,
        );
        let w = &serde_json::to_value(&e[0].body).unwrap()["windows"]["five_hour"];
        assert_eq!(
            (w["status"].as_str(), w["usedPct"].as_f64()),
            (Some("rejected"), Some(50.0))
        );
        assert!(t.line(&json!({"type":"rate_limit_event"}), &no).is_empty());
        assert!(t
            .line(
                &json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}),
                &no
            )
            .is_empty());
        assert_eq!(t.unknown, 0);
        // The CLI's words are cleaned and cut.
        let e = t.line(&rl("x\u{7}y", 0.1, 1, &"s".repeat(100)), &no);
        let v = serde_json::to_value(&e[0].body).unwrap();
        assert_eq!(v["windows"]["xy"]["status"].as_str().unwrap().chars().count(), 64);
        // Bounded: past MAX_LIMIT_WINDOWS a new name is dropped, a known one still updates.
        for i in 0..20 {
            t.line(&rl(&format!("w{i}"), 0.1, 1, "allowed"), &no);
        }
        assert_eq!(t.limits.len(), MAX_LIMIT_WINDOWS);
        assert_eq!(t.line(&rl("seven_day", 0.9, 1_795_400_000, "allowed"), &no).len(), 1);
        let back: TState = serde_json::from_value(serde_json::to_value(&t).unwrap()).unwrap();
        assert_eq!(back.limits, t.limits);
    }

    fn started(e: &[Emit]) -> Value {
        serde_json::to_value(&e[0].body).unwrap()
    }

    /// A long tool's heartbeat: the first at once, then one per 30 s per call,
    /// none after the call ended or for a call never shown, a helper's under its
    /// parent, and a heartbeat without a usable time gives nothing.
    #[test]
    fn tool_progress_is_throttled_per_call() {
        // proof:agent-events/progress
        let hb = |id: &str, secs: Value| json!({"type":"tool_progress","tool_use_id":id,"tool_name":"Bash","elapsed_time_seconds":secs,"heartbeat":true,"session_id":"S","uuid":"u"});
        let mut t = TState::default();
        use_tool(&mut t, "t1", "Bash", json!({"command":"cargo test"}));
        use_tool(&mut t, "t2", "Bash", json!({"command":"npm test"}));
        t.now_ms = 1_000;
        let e = t.line(&hb("t1", json!(5)), &no);
        assert_eq!(e.len(), 1);
        assert_eq!(
            started(&e),
            json!({"type":"tool.progress","toolId":"t1","tool":"Bash","elapsedMs":5000})
        );
        assert!(e[0].agent_path.is_none());
        assert!(e[0].body.ephemeral());
        // Within 30 s of the last one: nothing for t1, but t2 has its own clock.
        t.now_ms = 1_000 + PROGRESS_EVERY_MS - 1;
        assert!(t.line(&hb("t1", json!(34)), &no).is_empty());
        assert_eq!(t.line(&hb("t2", json!(1.25)), &no).len(), 1);
        t.now_ms = 1_000 + PROGRESS_EVERY_MS;
        let e = t.line(&hb("t1", json!(35)), &no);
        assert_eq!(started(&e)["elapsedMs"], 35_000);
        // No usable time: nothing, and the clock is not reset.
        t.now_ms += PROGRESS_EVERY_MS;
        for bad in [json!(null), json!("12"), json!(-1)] {
            assert!(t.line(&hb("t1", bad), &no).is_empty());
        }
        assert_eq!(t.line(&hb("t1", json!(70)), &no).len(), 1);
        // After its result: nothing more for that call.
        result_of(&mut t, "t1", json!("ok"), false);
        assert!(!t.progress_at.contains_key("t1"));
        t.now_ms += 10 * PROGRESS_EVERY_MS;
        assert!(t.line(&hb("t1", json!(400)), &no).is_empty());
        // A call this chat never showed, and a heartbeat without an id.
        assert!(t.line(&hb("nope", json!(3)), &no).is_empty());
        assert!(t
            .line(&json!({"type":"tool_progress","elapsed_time_seconds":3}), &no)
            .is_empty());
        // A helper's tool comes under the helper; the name falls back to the call's.
        t.line(
            &json!({"type":"assistant","parent_tool_use_id":"task1","message":{"id":"h","content":[{"type":"tool_use","id":"c1","name":"Grep","input":{"pattern":"x"}}]}}),
            &no,
        );
        let e = t.line(
            &json!({"type":"tool_progress","tool_use_id":"c1","elapsed_time_seconds":2,"parent_tool_use_id":"task1"}),
            &no,
        );
        assert_eq!(e[0].agent_path.as_deref(), Some("task1"));
        assert_eq!(started(&e)["tool"], "Grep");
        assert_eq!(t.unknown, 0);
        // The throttle clock is the host's, never saved with the state.
        assert!(serde_json::to_value(&t).unwrap().get("progress_at").is_none());
    }

    fn use_tool(t: &mut TState, id: &str, name: &str, input: Value) -> Vec<Emit> {
        t.line(
            &json!({"type":"assistant","message":{"id":format!("m-{id}"),"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}}),
            &no,
        )
    }

    fn result_of(t: &mut TState, id: &str, content: Value, error: bool) -> Value {
        let e = t.line(
            &json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"content":content,"is_error":error}]}}),
            &no,
        );
        serde_json::to_value(&e[0].body).unwrap()
    }

    /// One line per kind of call: the name, the object and the refinement a
    /// reader builds its own line from, and the old title beside them.
    #[test]
    fn a_call_says_what_it_is() {
        let mut t = TState::default();
        let mut facts = |name: &str, input: Value| {
            let v = started(&use_tool(&mut t, "x", name, input));
            assert!(
                v["title"].as_str().is_some_and(|x| !x.is_empty()),
                "the old title stays: {v}"
            );
            (
                v["kind"].as_str().unwrap().to_string(),
                v["name"].as_str().map(str::to_owned),
                v["subject"].as_str().map(str::to_owned),
                v["variant"].as_str().map(str::to_owned),
                v["server"].as_str().map(str::to_owned),
            )
        };
        let f = |k: &str, n: &str, sub: Option<&str>, var: Option<&str>| {
            (
                k.to_string(),
                Some(n.to_string()),
                sub.map(str::to_owned),
                var.map(str::to_owned),
                None::<String>,
            )
        };
        assert_eq!(
            facts("Bash", json!({"command":"npm test -- auth"})),
            f("execute", "Bash", Some("npm test -- auth"), None)
        );
        assert_eq!(
            facts("Read", json!({"file_path":"/w/src/auth.ts"})),
            f("read", "Read", Some("/w/src/auth.ts"), None)
        );
        assert_eq!(
            facts("LS", json!({"path":"/w/src"})),
            f("read", "LS", Some("/w/src"), Some("list"))
        );
        assert_eq!(
            facts("Edit", json!({"file_path":"/w/a.ts","old_string":"a","new_string":"b"})),
            f("edit", "Edit", Some("/w/a.ts"), None)
        );
        assert_eq!(
            facts("NotebookEdit", json!({"notebook_path":"/w/n.ipynb"})),
            f("edit", "NotebookEdit", Some("/w/n.ipynb"), None)
        );
        // `no`: the path does not exist yet, so the write creates it.
        assert_eq!(
            facts("Write", json!({"file_path":"/w/docs/plan.md","content":"x"})),
            f("edit", "Write", Some("/w/docs/plan.md"), Some("create"))
        );
        assert_eq!(
            facts("Grep", json!({"pattern":"useAuth","path":"src"})),
            f("search", "Grep", Some("useAuth"), None)
        );
        assert_eq!(
            facts("Glob", json!({"pattern":"**/*.test.ts"})),
            f("search", "Glob", Some("**/*.test.ts"), Some("glob"))
        );
        assert_eq!(
            facts("WebFetch", json!({"url":"https://example.com/docs/api"})),
            f("fetch", "WebFetch", Some("https://example.com/docs/api"), None)
        );
        assert_eq!(
            facts("WebSearch", json!({"query":"expo push limits"})),
            f("fetch", "WebSearch", Some("expo push limits"), Some("web_search"))
        );
        assert_eq!(
            facts("Task", json!({"description":"check the auth changes","prompt":"…"})),
            f("other", "Task", Some("check the auth changes"), Some("agent"))
        );
        assert_eq!(
            facts("TodoWrite", json!({"todos":[]})),
            f("think", "TodoWrite", None, Some("plan"))
        );
        assert_eq!(
            facts("ExitPlanMode", json!({"plan":"x"})),
            f("think", "ExitPlanMode", None, Some("plan"))
        );
        assert_eq!(
            facts("AskUserQuestion", json!({"questions":[]})),
            f("other", "AskUserQuestion", None, Some("question"))
        );
        assert_eq!(facts("Skill", json!({"skill":"x"})), f("other", "Skill", None, None));
        // An MCP tool: its own name and its server apart.
        assert_eq!(
            facts("mcp__tracker__create_issue", json!({"title":"Fix login"})),
            (
                "other".into(),
                Some("create_issue".into()),
                None,
                Some("mcp".into()),
                Some("tracker".into())
            )
        );
        // A write to a file that exists is an edit, not a creation.
        let yes = |_: &str| true;
        let e = TState::default().line(
            &json!({"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"w","name":"Write","input":{"file_path":"/w/a.md","content":"x"}}]}}),
            &yes,
        );
        assert!(started(&e).get("variant").is_none());
    }

    /// The object is one line, without control sequences, of a bounded length.
    #[test]
    fn a_subject_is_one_clean_line() {
        let mut t = TState::default();
        let v = started(&use_tool(
            &mut t,
            "a",
            "Bash",
            json!({"command":"  echo one \\\n  && \u{1b}[31mecho two\u{1b}[0m\r\necho ✓ done\u{7}\n"}),
        ));
        assert_eq!(v["subject"], "echo one \\⏎  && echo two⏎echo ✓ done");
        assert_eq!(v["title"], "Ran `echo one \\…`");
        let long = "é".repeat(1000);
        let v = started(&use_tool(&mut t, "b", "Bash", json!({ "command": long })));
        let sub = v["subject"].as_str().unwrap();
        assert_eq!(
            sub.chars().count(),
            MAX_TOOL_SUBJECT + 1,
            "cut, with the mark that it was"
        );
        assert!(sub.ends_with('…'));
        // Nothing to name: no subject at all (never an empty one).
        let v = started(&use_tool(&mut t, "c", "Bash", json!({"command":" \n "})));
        assert!(v.get("subject").is_none());
        // A tool name is not trusted to be short or clean either.
        let v = started(&use_tool(
            &mut t,
            "d",
            &format!("x\u{1b}[2J{}", "n".repeat(200)),
            json!({}),
        ));
        assert_eq!(v["name"].as_str().unwrap().chars().count(), MAX_TOOL_NAME + 1);
        assert!(!v.to_string().contains("\\u001b"), "{v}");
    }

    /// The start of what was read, found or fetched; the end of what a command printed.
    #[test]
    fn long_output_keeps_the_end_that_matters() {
        let big = format!("HEAD{}TAIL", "é".repeat(MAX_TOOL_OUTPUT));
        for (name, kept) in [
            ("Read", "head"),
            ("LS", "head"),
            ("Grep", "head"),
            ("Glob", "head"),
            ("WebFetch", "head"),
            ("WebSearch", "head"),
            ("Bash", "tail"),
            ("Edit", "tail"),
            ("Task", "tail"),
            ("mcp__s__t", "tail"),
            ("Unknown", "tail"),
        ] {
            let mut t = TState::default();
            use_tool(&mut t, "a", name, json!({}));
            let v = result_of(&mut t, "a", json!(big), false);
            let out = v["output"].as_str().unwrap();
            assert_eq!(v["outputKept"], kept, "{name}");
            assert_eq!(v["outputBytes"], big.len(), "{name}: the size of the whole output");
            assert!(out.len() <= MAX_TOOL_OUTPUT + 4, "{name}: {}", out.len());
            if kept == "head" {
                assert!(
                    out.starts_with("HEAD") && out.ends_with('…') && !out.contains("TAIL"),
                    "{name}"
                );
            } else {
                assert!(
                    out.ends_with("TAIL") && out.starts_with('…') && !out.contains("HEAD"),
                    "{name}"
                );
            }
        }
        // Output that fits is whole and says so by saying nothing.
        let mut t = TState::default();
        use_tool(&mut t, "a", "Bash", json!({"command":"echo hi"}));
        let v = result_of(&mut t, "a", json!("hi\n"), false);
        assert_eq!(v["output"], "hi\n");
        assert_eq!(v["outputBytes"], 3);
        assert!(v.get("outputKept").is_none());
        // No output: no size either.
        use_tool(&mut t, "b", "Bash", json!({"command":"true"}));
        let v = result_of(&mut t, "b", json!(""), false);
        assert_eq!(v, json!({"type":"tool.done","toolId":"b","status":"completed"}));
    }

    #[test]
    fn output_loses_its_control_sequences_before_it_is_cut() {
        let mut t = TState::default();
        use_tool(&mut t, "a", "Bash", json!({"command":"npm test"}));
        let v = result_of(
            &mut t,
            "a",
            json!("Exit code 1\n\u{1b}[31mFAIL\u{1b}[0m a.test.ts\r\n\u{1b}]0;✓ done\u{7}50%\r100%"),
            true,
        );
        assert_eq!(v["output"], "Exit code 1\nFAIL a.test.ts\n50%\n100%");
        assert_eq!(v["summary"], "Exit code 1…");
        assert_eq!(v["status"], "failed");
        assert_eq!(v["exitCode"], 1);
        // A sequence that would straddle the cut is gone before the cut is made.
        let noisy = format!("{}END", "\u{1b}[1mx\u{1b}[0m".repeat(MAX_TOOL_OUTPUT));
        use_tool(&mut t, "b", "Bash", json!({"command":"x"}));
        let v = result_of(&mut t, "b", json!(noisy), false);
        let out = v["output"].as_str().unwrap();
        assert!(
            out.ends_with("xxxEND") && !out.contains('\u{1b}') && !out.contains('['),
            "{}",
            &out[out.len() - 20..]
        );
        assert_eq!(v["outputBytes"], noisy.len());
    }

    #[test]
    fn facts_of_a_result() {
        // The exit code is only in a failed command's own words.
        for (text, code) in [
            ("Exit code 1\nboom", Some(1)),
            ("Exit code 127", Some(127)),
            ("Error: Exit code 2\nx", Some(2)),
            ("Exit code -1", Some(-1)),
            ("boom\nExit code 1", None),
            ("Exit code", None),
            ("Exit code x", None),
            ("", None),
        ] {
            assert_eq!(exit_code(text), code, "{text:?}");
        }
        let mut t = TState::default();
        // Not from a tool that is not a command, and not from one that worked.
        use_tool(&mut t, "a", "Read", json!({"file_path":"/w/a"}));
        assert!(result_of(&mut t, "a", json!("Exit code 3"), true)
            .get("exitCode")
            .is_none());
        use_tool(&mut t, "b", "Bash", json!({"command":"echo Exit code 3"}));
        assert!(result_of(&mut t, "b", json!("Exit code 3"), false)
            .get("exitCode")
            .is_none());

        // Images: what and how big, never the bytes.
        use_tool(&mut t, "c", "Read", json!({"file_path":"/w/shot.png"}));
        let data = "QUJD".repeat(1000) + "QUI=";
        let v = result_of(
            &mut t,
            "c",
            json!([{"type":"text","text":"a screenshot"},
                   {"type":"image","source":{"type":"base64","media_type":"image/png","data":data}},
                   {"type":"image","source":{"type":"base64","data":"QQ=="}},
                   {"type":"image"}]),
            false,
        );
        assert_eq!(
            v["attachments"],
            json!([{"mime":"image/png","bytes":3002},{"mime":"image","bytes":1},{"mime":"image","bytes":0}])
        );
        assert_eq!(v["output"], "a screenshot\n[image]\n[image]\n[image]");
        assert!(!v.to_string().contains("QUJD"), "no image bytes in the event");
        let many: Vec<Value> = (0..50)
            .map(|_| json!({"type":"image","source":{"data":"QQ=="}}))
            .collect();
        use_tool(&mut t, "d", "Read", json!({}));
        assert_eq!(
            result_of(&mut t, "d", json!(many), false)["attachments"]
                .as_array()
                .unwrap()
                .len(),
            MAX_TOOL_ATTACHMENTS
        );

        // A count and a time, where the CLI's structured result beside the text gives them.
        let mut counted = |name: &str, r: Value| {
            use_tool(&mut t, "e", name, json!({}));
            let e = t.line(
                &json!({"type":"user","tool_use_result":r,"message":{"content":[{"type":"tool_result","tool_use_id":"e","content":"x"}]}}),
                &no,
            );
            serde_json::to_value(&e[0].body).unwrap()
        };
        let v = counted("Glob", json!({"numFiles":14,"durationMs":31,"filenames":[]}));
        assert_eq!(
            (v["resultCount"].as_u64(), v["durationMs"].as_u64()),
            (Some(14), Some(31))
        );
        assert_eq!(
            counted("Grep", json!({"mode":"files_with_matches","numFiles":3}))["resultCount"],
            3
        );
        assert_eq!(
            counted("Grep", json!({"mode":"content","numFiles":3,"numLines":40}))["resultCount"],
            40
        );
        assert_eq!(
            counted("Grep", json!({"mode":"count","numFiles":3,"numMatches":7}))["resultCount"],
            7
        );
        assert!(counted("Bash", json!({"numFiles":3})).get("resultCount").is_none());
        assert!(counted("Glob", json!("Error: no")).get("resultCount").is_none());
        assert!(counted("Glob", json!({"numFiles":"many","durationMs":-4}))
            .get("resultCount")
            .is_none());
    }

    fn hook(name: &str, input: Value, id: Option<&str>) -> Value {
        let mut v = json!({"hook_event_name":"PermissionRequest","tool_name":name,"tool_input":input});
        if let Some(id) = id {
            v["tool_use_id"] = json!(id);
        }
        v
    }

    #[test]
    fn a_refused_call_is_denied_not_failed() {
        // The hook named the call.
        let mut t = TState::default();
        use_tool(&mut t, "a", "Bash", json!({"command":"git push"}));
        use_tool(&mut t, "b", "Bash", json!({"command":"git push"}));
        t.deny(&hook("Bash", json!({"command":"git push"}), Some("b")));
        assert_eq!(result_of(&mut t, "a", json!("boom"), true)["status"], "failed");
        let v = result_of(&mut t, "b", json!("Permission denied: no\nmore"), true);
        assert_eq!(
            (v["status"].as_str(), v["summary"].as_str()),
            (Some("denied"), Some("Permission denied: no…"))
        );
        assert!(v.get("exitCode").is_none());
        assert!(t.denials.is_empty());

        // The hook did not: the stream's own tool and input find the call, key order aside.
        let mut t = TState::default();
        use_tool(&mut t, "a", "Bash", json!({"command":"rm -rf x","description":"clean"}));
        use_tool(&mut t, "b", "Bash", json!({"command":"ls"}));
        t.deny(&hook("Bash", json!({"description":"clean","command":"rm -rf x"}), None));
        assert_eq!(result_of(&mut t, "b", json!("no such dir"), true)["status"], "failed");
        assert_eq!(result_of(&mut t, "a", json!("denied"), true)["status"], "denied");

        // The refusal can arrive before the call is announced.
        let mut t = TState::default();
        t.deny(&hook("Write", json!({"file_path":"/etc/hosts","content":"x"}), None));
        use_tool(&mut t, "a", "Write", json!({"file_path":"/etc/hosts","content":"x"}));
        let e = t.line(
            &json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a","content":"blocked","is_error":true}]}}),
            &no,
        );
        assert_eq!(serde_json::to_value(&e[0].body).unwrap()["status"], "denied");
        assert_eq!(e.len(), 1, "a refused edit changed no file");

        // Another tool, another input, or a result that is not an error: not this call.
        let mut t = TState::default();
        use_tool(&mut t, "a", "Bash", json!({"command":"ls"}));
        t.deny(&hook("Bash", json!({"command":"ls -la"}), None));
        t.deny(&hook("Read", json!({"command":"ls"}), None));
        assert_eq!(result_of(&mut t, "a", json!("x"), true)["status"], "failed");
        use_tool(&mut t, "b", "Bash", json!({"command":"ls -la"}));
        assert_eq!(result_of(&mut t, "b", json!("x"), false)["status"], "completed");

        // Two identical calls in flight and no id: which one was refused is not known, so
        // neither is called denied.
        let mut t = TState::default();
        use_tool(&mut t, "a", "Bash", json!({"command":"make"}));
        use_tool(&mut t, "b", "Bash", json!({"command":"make"}));
        t.deny(&hook("Bash", json!({"command":"make"}), None));
        assert_eq!(result_of(&mut t, "a", json!("x"), true)["status"], "failed");
        // Once its twin is closed there is one call it can be.
        assert_eq!(result_of(&mut t, "b", json!("x"), true)["status"], "denied");

        // A refusal does not outlive its turn, and the list is bounded.
        let mut t = TState::default();
        for _ in 0..200 {
            t.deny(&hook("Bash", json!({"command":"x"}), None));
        }
        assert_eq!(t.denials.len(), 64);
        t.line(&json!({"type":"result","subtype":"success"}), &no);
        assert!(t.denials.is_empty() && t.open.is_empty());
        t.deny(&json!({"tool_input":{}}));
        assert!(t.denials.is_empty(), "a payload that names no tool refuses nothing");
    }

    #[test]
    fn calls_open_at_an_interrupt_are_cancelled() {
        let mut t = TState::default();
        use_tool(&mut t, "a", "Bash", json!({"command":"sleep 60"}));
        use_tool(&mut t, "b", "Read", json!({"file_path":"/w/a"}));
        // A helper's call keeps its place under the helper.
        t.line(
            &json!({"type":"assistant","parent_tool_use_id":"a","message":{"id":"h","content":[{"type":"tool_use","id":"c","name":"Edit","input":{"file_path":"/w/a","old_string":"a","new_string":"b"}}]}}),
            &no,
        );
        result_of(&mut t, "b", json!("x"), false);
        t.interrupting = true;
        let e = t.line(
            &json!({"type":"result","subtype":"error_during_execution","is_error":true}),
            &no,
        );
        let v: Vec<Value> = e.iter().map(|x| serde_json::to_value(&x.body).unwrap()).collect();
        assert_eq!(
            v,
            [
                json!({"type":"tool.done","toolId":"a","status":"cancelled"}),
                json!({"type":"tool.done","toolId":"c","status":"cancelled"}),
                json!({"type":"turn.done","status":"interrupted"}),
            ]
        );
        assert_eq!(
            e.iter().map(|x| x.agent_path.as_deref()).collect::<Vec<_>>(),
            [None, Some("a"), None]
        );
        assert!(t.tools.is_empty() && t.open.is_empty() && t.edits.is_empty());
        // A turn that ends any other way leaves an open call as it was: nothing is invented.
        for (line, status) in [
            (json!({"type":"result","subtype":"success"}), "completed"),
            (
                json!({"type":"result","subtype":"error_max_turns","is_error":true}),
                "failed",
            ),
        ] {
            use_tool(&mut t, "z", "Bash", json!({"command":"x"}));
            let e = t.line(&line, &no);
            assert_eq!(e.len(), 1);
            assert_eq!(serde_json::to_value(&e[0].body).unwrap()["status"], status);
            assert!(t.tools.is_empty());
        }
        // The host's own end of a turn (the agent exited): the same events.
        use_tool(&mut t, "q", "Bash", json!({"command":"x"}));
        assert_eq!(t.cancel_open().len(), 1);
        assert!(t.cancel_open().is_empty());
    }

    #[test]
    fn thoughts_carry_their_time_and_hidden_ones_say_so() {
        let mut t = TState::default();
        let ev = |e: Value| json!({"type":"stream_event","event":e});
        let at = |t: &mut TState, ms: u64, v: Value| {
            t.now_ms = ms;
            t.line(&v, &no)
        };
        at(&mut t, 1_000, ev(json!({"type":"message_start","message":{"id":"m1"}})));
        at(
            &mut t,
            1_000,
            ev(json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}})),
        );
        at(
            &mut t,
            4_000,
            ev(json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}})),
        );
        at(&mut t, 7_200, ev(json!({"type":"content_block_stop","index":0})));
        let e = at(
            &mut t,
            7_300,
            json!({"type":"assistant","message":{"id":"m1","content":[{"type":"thinking","thinking":"Compare\u{1b}[1m both."}]}}),
        );
        assert_eq!(
            serde_json::to_value(&e[0].body).unwrap(),
            json!({"type":"thought.done","text":"Compare both.","durationMs":6200})
        );
        // A hidden thought: no words, the fact and the time.
        at(
            &mut t,
            8_000,
            ev(json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking"}})),
        );
        at(&mut t, 8_500, ev(json!({"type":"content_block_stop","index":1})));
        // A text block's stop is not a thought's.
        at(
            &mut t,
            8_600,
            ev(json!({"type":"content_block_start","index":2,"content_block":{"type":"text"}})),
        );
        at(&mut t, 9_900, ev(json!({"type":"content_block_stop","index":2})));
        let e = at(
            &mut t,
            9_950,
            json!({"type":"assistant","message":{"id":"m1","content":[{"type":"redacted_thinking","data":"opaque"}]}}),
        );
        assert_eq!(
            serde_json::to_value(&e[0].body).unwrap(),
            json!({"type":"thought.done","text":"","durationMs":500,"redacted":true})
        );
        assert!(t.thought_ms.is_empty());
        // No stream of the block (a helper's thought, an old CLI): the thought without a time.
        let e = at(
            &mut t,
            10_000,
            json!({"type":"assistant","parent_tool_use_id":"toolu_1","message":{"id":"h1","content":[{"type":"thinking","thinking":"helper"}]}}),
        );
        assert_eq!(
            serde_json::to_value(&e[0].body).unwrap(),
            json!({"type":"thought.done","text":"helper"})
        );
        assert_eq!(e[0].agent_path.as_deref(), Some("toolu_1"));
        // A time measured for one message is never given to another's thought.
        at(
            &mut t,
            11_000,
            ev(json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}})),
        );
        at(&mut t, 12_000, ev(json!({"type":"content_block_stop","index":0})));
        let e = at(
            &mut t,
            12_100,
            json!({"type":"assistant","message":{"id":"other","content":[{"type":"thinking","thinking":"x"}]}}),
        );
        assert!(serde_json::to_value(&e[0].body).unwrap().get("durationMs").is_none());
        at(
            &mut t,
            13_000,
            ev(json!({"type":"message_start","message":{"id":"m2"}})),
        );
        assert!(t.thought_ms.is_empty() && t.think_start.is_none());
        // A clock that went back gives 0, never a negative or a huge time.
        at(
            &mut t,
            13_000,
            ev(json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}})),
        );
        at(&mut t, 12_000, ev(json!({"type":"content_block_stop","index":0})));
        assert_eq!(t.thought_ms, [0]);
    }

    /// A state saved by a runner from before these fields still loads, and
    /// the clock is not part of what is saved.
    #[test]
    fn a_failed_turn_says_so_in_words() {
        let no = |_: &str| false;
        let mut t = TState::default();
        for (line, want) in [
            (
                json!({"type":"result","subtype":"error_during_execution","is_error":true}),
                "The agent hit an error while working.",
            ),
            (
                json!({"type":"result","subtype":"error_during_execution","is_error":true,"errors":["", "No conversation found"]}),
                "No conversation found",
            ),
            (
                json!({"type":"result","subtype":"error_max_turns","is_error":true}),
                "The agent reached its turn limit.",
            ),
            (
                json!({"type":"result","subtype":"error_x","is_error":true}),
                "The agent's turn failed.",
            ),
        ] {
            let e = t.line(&line, &no);
            assert_eq!(serde_json::to_value(&e[0].body).unwrap()["error"], want);
        }
    }
    #[test]
    fn an_older_saved_state_still_loads() {
        let old = json!({"vendor_session":"S","tools":{"toolu_1":"Bash"},"interrupting":true,"edits":{}});
        let mut t: TState = serde_json::from_value(old).unwrap();
        assert!(t.open.is_empty() && t.denials.is_empty());
        // Its open call is still cancelled, and still called failed when it errors.
        let e = t.line(
            &json!({"type":"result","subtype":"error_during_execution","is_error":true}),
            &no,
        );
        assert_eq!(e.len(), 2);
        let mut t = TState {
            now_ms: 99,
            ..TState::default()
        };
        use_tool(&mut t, "a", "Bash", json!({"command":"x"}));
        let saved = serde_json::to_value(&t).unwrap();
        assert!(saved.get("now_ms").is_none());
        let back: TState = serde_json::from_value(saved).unwrap();
        assert_eq!(back.open, t.open);
    }

    #[test]
    fn fingerprints() {
        assert_eq!(
            fingerprint(&json!({"a":1,"b":{"c":[1,2],"d":"x"}})),
            fingerprint(&json!({"b":{"d":"x","c":[1,2]},"a":1}))
        );
        assert_ne!(fingerprint(&json!({"a":1})), fingerprint(&json!({"a":"1"})));
        assert_ne!(fingerprint(&json!({"a":[1,2]})), fingerprint(&json!({"a":[2,1]})));
        assert_ne!(fingerprint(&json!({"a,b":1})), fingerprint(&json!({"a":1,"b":1})));
        assert_eq!(fingerprint(&Value::Null).len(), 24);
    }

    #[test]
    fn a_permission_need_names_its_risk_class() {
        let native = |c: &str| json!({"hook_event_name": "PermissionRequest", "tool_name": "Bash", "tool_input": {"command": c}});
        let it = needs_item(&native("git push origin main"), "n1", "2026-01-01T00:00:00Z", "/w").unwrap();
        assert_eq!((it.risk.as_str(), it.risk_class.as_deref()), ("high", Some("git_push")));
        let it = needs_item(&native("npm test"), "n2", "2026-01-01T00:00:00Z", "/w").unwrap();
        assert_eq!((it.risk.as_str(), it.risk_class), ("normal", None));
    }

    #[test]
    fn risk_classes() {
        let b = |c: &str| risk("Bash", &json!({ "command": c }), "/w");
        assert_eq!(b("git push origin main"), Some("Pushes to a remote"));
        assert_eq!(b("git -C x push"), Some("Pushes to a remote"));
        assert_eq!(b("npm install --save-dev vitest"), Some("Installs packages"));
        assert_eq!(b("rm -rf ~/old"), Some("Deletes files outside the project"));
        assert_eq!(b("curl https://x"), Some("Uses the network"));
        assert_eq!(b("cat .env"), Some("Reads credentials"));
        assert_eq!(b("npm test"), None);
        assert_eq!(b("rm -rf build"), None);
        assert_eq!(
            risk("Write", &json!({"file_path": "/etc/hosts"}), "/w"),
            Some("Changes files outside the project")
        );
        assert_eq!(risk("Write", &json!({"file_path": "/w/a.md"}), "/w"), None);
        assert_eq!(
            risk("Read", &json!({"file_path": "/w/.env"}), "/w"),
            Some("Reads credentials")
        );
    }

    #[test]
    fn replies_for_each_answer() {
        let native = json!({"hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"npm test"},
            "permission_suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"npm test"}],"behavior":"allow","destination":"localSettings"}]});
        let it = needs_item(&native, "n1", "t", "/w").unwrap();
        assert_eq!(it.options, ["allow_once", "allow_session", "deny"]);
        assert_eq!(it.title, "Run `npm test`");
        let r = |kind: &str| Response {
            kind: kind.into(),
            ..Default::default()
        };
        let out = reply(&it, &native, &r("allow_session")).unwrap();
        assert_eq!(
            out["hookSpecificOutput"]["decision"]["updatedPermissions"][0]["destination"],
            "session"
        );
        let deny = reply(
            &it,
            &native,
            &Response {
                kind: "deny".into(),
                message: Some("use pnpm".into()),
                answers: None,
            },
        )
        .unwrap();
        assert_eq!(deny["hookSpecificOutput"]["decision"]["message"], "use pnpm");
        assert!(reply(&it, &native, &r("approve_plan")).is_err());
        // High risk: no allow_session.
        let hi = needs_item(&json!({"hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"git push"},"permission_suggestions":[{}]}), "n2", "t", "/w").unwrap();
        assert_eq!((hi.risk.as_str(), hi.options.len()), ("high", 2));
    }

    /// Each top-level request's usage becomes `agent.context`: at most one per
    /// 30 s, the turn's last always before `turn.done`, the fill in percent once
    /// a `result` named the model's window, a helper's requests never, and a
    /// reply cut off at its length limit (or refused) also gives a notice.
    #[test]
    fn agent_context_from_stream_usage_is_throttled() {
        // proof:agent-events/context
        let ev = |e: Value| json!({"type":"stream_event","event":e,"parent_tool_use_id":null});
        let start = |id: &str, input: u64, read: u64, write: u64| {
            ev(
                json!({"type":"message_start","message":{"id":id,"model":"claude-sonnet-5-5","usage":{
                "input_tokens":input,"cache_read_input_tokens":read,"cache_creation_input_tokens":write,"output_tokens":16}}}),
            )
        };
        let delta = |stop: &str, out: u64| {
            ev(json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":out}}))
        };
        let types = |e: &[Emit]| e.iter().map(|x| x.body.kind()).collect::<Vec<_>>();
        let mut t = TState {
            now_ms: 1_000,
            ..TState::default()
        };
        // The first request: sent when it ends, with no percentage (no window known yet).
        assert!(t.line(&start("m1", 2, 0, 18_123), &no).is_empty());
        let e = t.line(&delta("tool_use", 118), &no);
        assert_eq!(types(&e), ["agent.context"]);
        assert!(e[0].body.ephemeral() && e[0].agent_path.is_none());
        assert_eq!(
            serde_json::to_value(&e[0].body).unwrap(),
            json!({"type":"agent.context","inputTokens":2,"cacheReadTokens":0,"cacheWriteTokens":18123,"outputTokens":118,"model":"claude-sonnet-5-5"})
        );
        // Within 30 s: held back; the turn's end sends the latest, before turn.done.
        t.now_ms = 1_000 + CONTEXT_EVERY_MS - 1;
        t.line(&start("m2", 3, 18_123, 124), &no);
        assert!(t.line(&delta("end_turn", 151), &no).is_empty());
        let result =
            json!({"type":"result","subtype":"success","modelUsage":{"claude-sonnet-5-5":{"contextWindow":1_000_000}}});
        let e = t.line(&result, &no);
        assert_eq!(types(&e), ["agent.context", "turn.done"]);
        let c = serde_json::to_value(&e[0].body).unwrap();
        assert_eq!(
            (c["inputTokens"].as_u64(), c["outputTokens"].as_u64()),
            (Some(3), Some(151))
        );
        // The window from that result: (3 + 18123 + 124) / 1M = 1.825 % → 1.8.
        assert_eq!(c["contextPct"], 1.8);
        assert_eq!(t.windows.get("claude-sonnet-5-5"), Some(&1_000_000));
        // A later turn: 30 s on, the percentage is known from the start.
        t.now_ms += CONTEXT_EVERY_MS;
        t.line(&start("m3", 1, 500_000, 0), &no);
        let e = t.line(&delta("max_tokens", 64_000), &no);
        assert_eq!(types(&e), ["notice", "agent.context"]);
        let ChatBody::Notice { code, text, .. } = &e[0].body else {
            panic!()
        };
        assert_eq!(
            (code.as_str(), text.as_str()),
            ("max_tokens", "The agent's reply was cut off at its length limit.")
        );
        assert!(!e[0].body.ephemeral());
        assert_eq!(serde_json::to_value(&e[1].body).unwrap()["contextPct"], 50.0);
        // A refusal is told even when the reading is held back.
        t.line(&start("m4", 1, 0, 0), &no);
        let e = t.line(&delta("refusal", 3), &no);
        assert_eq!(types(&e), ["notice"]);
        let ChatBody::Notice { code, .. } = &e[0].body else {
            panic!()
        };
        assert_eq!(code, "refusal");
        // Nothing pending after a flush: a turn with no request sends no reading.
        t.line(&result, &no);
        assert_eq!(types(&t.line(&result, &no)), ["turn.done"]);
        // A helper's requests, and a request with no counts, give nothing.
        t.now_ms += 10 * CONTEXT_EVERY_MS;
        let mut helper = start("h1", 9, 9, 9);
        helper["parent_tool_use_id"] = json!("task1");
        t.line(&helper, &no);
        let mut hd = delta("max_tokens", 9);
        hd["parent_tool_use_id"] = json!("task1");
        assert!(t.line(&hd, &no).is_empty());
        t.line(&ev(json!({"type":"message_start","message":{"id":"m5"}})), &no);
        assert!(t.line(&delta("end_turn", 1), &no).is_empty());
        assert_eq!(t.unknown, 0);
        // The window is saved with the state; the throttle and the pending reading are not.
        let saved = serde_json::to_value(&t).unwrap();
        assert_eq!(saved["windows"]["claude-sonnet-5-5"], 1_000_000);
        assert!(saved.get("ctx").is_none() && saved.get("ctx_at").is_none());
    }

    /// The two `api_retry` lines are the real ones from the recorded session
    /// (tests/fixtures/claude-stream, CLI 2.1.332: `error` is a string).
    #[test]
    fn api_retries_are_counted_on_the_turn_proof_agent_events_retries() {
        // proof:agent-events/retries
        let mut t = TState::default();
        let real = [
            r#"{"type":"system","subtype":"api_retry","attempt":1,"max_retries":10,"retry_delay_ms":547,"error_status":529,"error":"overloaded","session_id":"S","uuid":"u1"}"#,
            r#"{"type":"system","subtype":"api_retry","attempt":2,"max_retries":10,"retry_delay_ms":1101,"error_status":529,"error":"overloaded","session_id":"S","uuid":"u2"}"#,
        ];
        let first = t.line(&serde_json::from_str(real[0]).unwrap(), &no);
        assert_eq!(
            first.iter().map(|e| &e.body).collect::<Vec<_>>(),
            vec![&ChatBody::Notice {
                code: "api_retry".into(),
                text: "Retrying after overloaded.".into(),
                native: None
            }]
        );
        assert!(
            t.line(&serde_json::from_str(real[1]).unwrap(), &no).is_empty(),
            "only the first retry gives a row"
        );
        // An older CLI's object error, with no delay or status: still counted.
        assert!(t
            .line(
                &json!({"type":"system","subtype":"api_retry","error":{"type":"rate_limit_error\x1b[31m"}}),
                &no
            )
            .is_empty());
        let done = t.line(&json!({"type":"result","subtype":"success","duration_ms":9}), &no);
        let Some(ChatBody::TurnDone { usage: Some(u), .. }) = done.last().map(|e| &e.body) else {
            panic!("no turn.done usage: {done:?}");
        };
        assert_eq!(u["retryCount"], json!(3));
        assert_eq!(
            u["retries"],
            json!([
                {"attempt": 1, "delayMs": 547, "status": 529, "error": "overloaded"},
                {"attempt": 2, "delayMs": 1101, "status": 529, "error": "overloaded"},
                {"attempt": 3, "error": "rate_limit_error"},
            ])
        );
        assert_eq!(u["durationMs"], json!(9));

        // The next turn starts from nothing: its first retry shows again, and a turn
        // without retries carries neither field.
        let again = t.line(&serde_json::from_str(real[0]).unwrap(), &no);
        assert_eq!(again.len(), 1);
        let done = t.line(&json!({"type":"result","subtype":"success"}), &no);
        let Some(ChatBody::TurnDone { usage: Some(u), .. }) = done.last().map(|e| &e.body) else {
            panic!()
        };
        assert_eq!(u["retryCount"], json!(1));
        let done = t.line(&json!({"type":"result","subtype":"success","duration_ms":1}), &no);
        let Some(ChatBody::TurnDone { usage: Some(u), .. }) = done.last().map(|e| &e.body) else {
            panic!()
        };
        assert!(u.get("retryCount").is_none() && u.get("retries").is_none());
    }

    #[test]
    fn turn_done_lists_only_the_newest_retries() {
        let mut t = TState::default();
        for i in 1..=(MAX_TURN_RETRIES as u64 + 5) {
            t.line(
                &json!({"type":"system","subtype":"api_retry","attempt":i,"error":"overloaded"}),
                &no,
            );
        }
        let done = t.line(
            &json!({"type":"result","subtype":"error_during_execution","is_error":true}),
            &no,
        );
        let Some(ChatBody::TurnDone {
            usage: Some(u), status, ..
        }) = done.last().map(|e| &e.body)
        else {
            panic!()
        };
        assert_eq!(status, "failed");
        assert_eq!(u["retryCount"], json!(MAX_TURN_RETRIES + 5));
        let list = u["retries"].as_array().unwrap();
        assert_eq!(list.len(), MAX_TURN_RETRIES);
        assert_eq!(list[0]["attempt"], json!(6));
        assert_eq!(list[MAX_TURN_RETRIES - 1]["attempt"], json!(MAX_TURN_RETRIES + 5));
    }

    /// The `turn.done` usage of one turn, from the `result` line.
    fn done_usage(t: &mut TState, result: &Value) -> Value {
        let e = t.line(result, &no);
        let done = e
            .iter()
            .find(|e| matches!(e.body, ChatBody::TurnDone { .. }))
            .expect("turn.done");
        serde_json::to_value(&done.body).unwrap()["usage"].clone()
    }

    /// The `result` line is the real one from the recorded session
    /// (tests/fixtures/claude-stream, CLI 2.1.332), cut to the fields that matter.
    #[test]
    fn turn_done_usage_gains_models_cache_split_turns_proof_agent_events_turn_usage() {
        // proof:agent-events/turn-usage
        let real = r#"{"duration_api_ms":8734,"stop_reason":"end_turn","total_cost_usd":0.115175,"usage":{"input_tokens":6,"cache_creation_input_tokens":18650,"cache_read_input_tokens":36370,"output_tokens":317,"cache_creation":{"ephemeral_1h_input_tokens":18650,"ephemeral_5m_input_tokens":0}},"modelUsage":{"claude-sonnet-5-5":{"inputTokens":99,"outputTokens":99,"cacheReadInputTokens":99,"cacheCreationInputTokens":99,"costUSD":9.9}},"permission_denials":[],"is_error":false,"num_turns":3,"subtype":"success","result":"Both finished.","type":"result","duration_ms":55684,"model_usage_since_last_result":{"claude-sonnet-5-5":{"inputTokens":10,"outputTokens":387,"cacheReadInputTokens":48125,"cacheCreationInputTokens":31399,"webSearchRequests":0,"costUSD":0.115175,"contextWindow":1000000,"cacheCreationEphemeral5mInputTokens":12749,"cacheCreationEphemeral1hInputTokens":18650}}}"#;
        let u = done_usage(&mut TState::default(), &serde_json::from_str(real).unwrap());
        assert_eq!(
            u,
            json!({
                "inputTokens": 6, "outputTokens": 317, "cacheReadTokens": 36370, "cacheWriteTokens": 18650,
                "costUsd": 0.115175, "durationMs": 55684,
                // This turn's own per-model numbers, not the session's running `modelUsage`.
                "models": {"claude-sonnet-5-5": {"inputTokens": 10, "outputTokens": 387, "cacheReadTokens": 48125, "cacheWriteTokens": 31399, "costUsd": 0.115175}},
                "cacheWrite5mTokens": 0, "cacheWrite1hTokens": 18650,
                "numTurns": 3, "durationApiMs": 8734, "stopReason": "end_turn",
            })
        );
        // An older CLI with only `modelUsage` still gives `models`.
        let old = json!({"type":"result","subtype":"success","modelUsage":{"m":{"inputTokens":1,"costUSD":0.5}}});
        assert_eq!(
            done_usage(&mut TState::default(), &old)["models"],
            json!({"m": {"inputTokens": 1, "costUsd": 0.5}})
        );
        // Nothing made up: a line without the fields gives none of them, a wrong type is left out.
        let bare = json!({"type":"result","subtype":"success","stop_reason":null,"num_turns":"3","usage":{"cache_creation":{"ephemeral_5m_input_tokens":-1}}});
        assert_eq!(done_usage(&mut TState::default(), &bare), Value::Null);
    }

    #[test]
    fn turn_done_lists_refused_calls_with_reasons_never_input_proof_agent_events_turn_usage() {
        // proof:agent-events/turn-usage
        let mut t = TState::default();
        assert!(t
            .line(
                &json!({"type":"system","subtype":"permission_denied","tool_use_id":"tu1","tool_name":"Bash","message":"Permission to use Bash was denied.\nmore"}),
                &no
            )
            .is_empty());
        let r = json!({"type":"result","subtype":"success","permission_denials":[
            {"tool_name":"Bash","tool_use_id":"tu1","tool_input":{"command":"cat ~/.ssh/id_rsa SECRETFILE"}},
            {"tool_name":"Write","tool_use_id":"tu2","tool_input":{"content":"whole file"}},
            {"tool_use_id":"tu3"},
        ]});
        let u = done_usage(&mut t, &r);
        assert_eq!(
            u["permissionDenials"],
            json!([
                {"tool": "Bash", "toolId": "tu1", "reason": "Permission to use Bash was denied.…"},
                {"tool": "Write", "toolId": "tu2"},
            ])
        );
        assert!(!u.to_string().contains("SECRETFILE") && !u.to_string().contains("whole file"));
        // The reasons belong to their turn.
        assert!(t.denied_why.is_empty());
        let next = json!({"type":"result","subtype":"success","permission_denials":[{"tool_name":"Bash","tool_use_id":"tu1"}]});
        assert_eq!(
            done_usage(&mut t, &next)["permissionDenials"],
            json!([{"tool": "Bash", "toolId": "tu1"}])
        );
        // At most 50.
        let many: Vec<Value> = (0..80)
            .map(|i| json!({"tool_name":"Bash","tool_use_id":format!("x{i}")}))
            .collect();
        let u = done_usage(
            &mut t,
            &json!({"type":"result","subtype":"success","permission_denials":many}),
        );
        assert_eq!(u["permissionDenials"].as_array().unwrap().len(), 50);
    }
}
