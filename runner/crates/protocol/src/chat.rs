//! Agent chat (docs/protocol.md "Agent chat", docs/design/agent-chat.md §3).
//!
//! A chat is an agent CLI driven in its structured mode by the runner. The
//! runner turns the CLI's stream into the **normalised chat event model**
//! below (shaped after the Agent Client Protocol, so a native ACP agent maps
//! one to one), masks every string, numbers each durable event with a
//! per-session `seq` and keeps it in the session's log on the machine.
//!
//! On the wire an event travels in a binary **CHAT frame** (kind 4): the
//! pane-frame header with the session id in the id field and the event's
//! `seq` as the offset, and the event JSON as an opaque payload. The gateway
//! reads only the header, exactly as for terminal bytes, so end-to-end
//! encryption can later wrap the payload with no gateway change.
//!
//! - durable event: `offset` = its `seq` (1, 2, 3 … per session, never reused);
//! - `message.delta` is **ephemeral** (flag bit 1): not logged, no seq of its
//!   own; `offset` = the seq of the last durable event before it, so a relay
//!   forwards it only to a viewer that has everything up to that seq;
//! - GAP (bit 0): events before this one were pruned (30-day history) or lost.

use crate::codec::{encode_raw, parse_header, EncodeError, FLAG_GAP, KIND_CHAT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub use crate::codec::FLAG_EPHEMERAL;

/// The hello feature of a runner that serves chats.
pub const FEATURE_CHAT: &str = "chat";
/// An event is at most this large after masking (bigger fields are cut).
pub const MAX_EVENT_BYTES: usize = 256 * 1024;

/// A chat's own MCP choice (`chat.start {mcp}`): which of the CLI's MCP
/// servers it keeps, by the names the CLI gives them (`memory`,
/// `plugin:cortex:cortex`), and whether it gets only those. Kept with the
/// session, so a resume or wake starts the same way.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMcp {
    #[serde(default)]
    pub servers: Vec<String>,
    /// Only `servers`: the CLI's own MCP configuration and the account's
    /// connectors (claude.ai) are left out.
    #[serde(default)]
    pub strict: bool,
}
/// At most this many servers in a chat's `mcp.servers`.
pub const MAX_MCP_SERVERS: usize = 32;
/// The longest MCP server name.
pub const MAX_MCP_NAME: usize = 128;

// ── a chat's own environment (`chat.start` `env`, plan chat-start-env) ──
// The same rules as packages/protocol/src/chat.ts `chatEnvRefusal`: web checks them
// first, the runner again (the local `tmuxedo api` reaches it without web).

/// The hello feature of a runner that sets a `chat.start` `env` on the chat's
/// process. A start with `env` on a runner without it is refused
/// (`feature_missing`), never started without the env.
pub const FEATURE_CHAT_ENV: &str = "chat_env";
/// The hello feature of a runner whose `chat.start` and `chat.model` take a
/// `model` (passed to the agent plugin's `model_flag`), and that answers
/// `chat.models`: per chat agent, whether it takes a model, the aliases its
/// plugin declares, and the models its chats on this machine ran on. A caller
/// reads this instead of probing; a runner without it starts every chat on the
/// CLI's default.
pub const FEATURE_CHAT_MODEL: &str = "chat_model";
/// At most this many variables in a chat's `env`.
pub const CHAT_ENV_MAX_VARS: usize = 16;
/// A value's UTF-8 bytes.
pub const CHAT_ENV_MAX_VALUE_BYTES: usize = 8 * 1024;
/// Names plus values, in UTF-8 bytes.
pub const CHAT_ENV_MAX_TOTAL_BYTES: usize = 32 * 1024;
/// Names a chat may never set: they change how programs are found or loaded,
/// or run code at shell start.
pub const CHAT_ENV_DENY: &[&str] = &[
    "PATH",
    "HOME",
    "SHELL",
    "USER",
    "NODE_OPTIONS",
    "BASH_ENV",
    "ENV",
    "PROMPT_COMMAND",
];
pub const CHAT_ENV_DENY_PREFIXES: &[&str] = &["LD_", "DYLD_"];
pub const CHAT_ENV_DENY_SUFFIXES: &[&str] = &["_PRELOAD"];

/// `[A-Z_][A-Z0-9_]{0,63}`.
pub fn chat_env_name_ok(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_uppercase() || b[0] == b'_')
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

pub fn chat_env_name_denied(name: &str) -> bool {
    CHAT_ENV_DENY.contains(&name)
        || CHAT_ENV_DENY_PREFIXES.iter().any(|p| name.starts_with(p))
        || CHAT_ENV_DENY_SUFFIXES.iter().any(|s| name.ends_with(s))
}

/// A chat's own environment, checked. Its values are secrets: it is neither
/// `Serialize` nor `Debug`-printed with values, so it cannot land in a session
/// record, an event or a log by accident. Names may be shown.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct ChatEnv(std::collections::BTreeMap<String, String>);

impl ChatEnv {
    /// The variable names, sorted (what may be recorded).
    pub fn names(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
    /// `(name, value)` pairs, to set on the chat's process and nothing else.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for ChatEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ChatEnv").field(&self.names()).finish()
    }
}

/// Why a `chat.start` `env` is refused: `env_name_refused` (a denied name) or
/// `invalid_env` (anything else). It names the variable, never its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatEnvRefusal {
    pub code: &'static str,
    pub message: String,
    pub name: Option<String>,
}

fn env_refused(code: &'static str, message: String, name: Option<&str>) -> ChatEnvRefusal {
    ChatEnvRefusal {
        code,
        message,
        name: name.map(str::to_owned),
    }
}

/// `chat.start` `env`, checked. Absent, `null` or `{}` is no env (`None`).
pub fn parse_chat_env(v: Option<&Value>) -> Result<Option<ChatEnv>, ChatEnvRefusal> {
    let obj = match v {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(o)) => o,
        Some(_) => {
            return Err(env_refused(
                "invalid_env",
                "env must be an object of string to string.".into(),
                None,
            ))
        }
    };
    if obj.is_empty() {
        return Ok(None);
    }
    if obj.len() > CHAT_ENV_MAX_VARS {
        return Err(env_refused(
            "invalid_env",
            format!("env takes at most {CHAT_ENV_MAX_VARS} variables."),
            None,
        ));
    }
    let mut out = std::collections::BTreeMap::new();
    let mut total = 0usize;
    for (name, value) in obj {
        if !chat_env_name_ok(name) {
            let shown: String = name.chars().take(64).collect();
            let m = format!(
                "env name {} must match [A-Z_][A-Z0-9_]{{0,63}}.",
                Value::String(shown.clone())
            );
            return Err(env_refused("invalid_env", m, Some(&shown)));
        }
        if chat_env_name_denied(name) {
            return Err(env_refused(
                "env_name_refused",
                format!("env may not set {name}."),
                Some(name),
            ));
        }
        let Some(value) = value.as_str() else {
            return Err(env_refused(
                "invalid_env",
                format!("env {name} must be a string."),
                Some(name),
            ));
        };
        if value.contains('\0') {
            return Err(env_refused(
                "invalid_env",
                format!("env {name} may not contain a NUL byte."),
                Some(name),
            ));
        }
        if value.len() > CHAT_ENV_MAX_VALUE_BYTES {
            return Err(env_refused(
                "invalid_env",
                format!("env {name} is over {CHAT_ENV_MAX_VALUE_BYTES} bytes."),
                Some(name),
            ));
        }
        total += name.len() + value.len();
        out.insert(name.clone(), value.to_owned());
    }
    if total > CHAT_ENV_MAX_TOTAL_BYTES {
        return Err(env_refused(
            "invalid_env",
            format!("env is over {CHAT_ENV_MAX_TOTAL_BYTES} bytes in all."),
            None,
        ));
    }
    Ok(Some(ChatEnv(out)))
}
// ── a chat's labels (`chat.start` `labels`, plan launcher-labels) ──
// The same rules as packages/protocol/src/chat.ts `chatLabelsRefusal`. Not secret: kept in
// the chat's record.

/// The hello feature of a runner that keeps a `chat.start` `labels` on the chat and gives
/// them to the agent on every start. Not in `RUNNER_FEATURES` until labels work end to end.
pub const FEATURE_CHAT_LABELS: &str = "chat_labels";
/// The only keys a chat's `labels` may carry.
pub const CHAT_LABEL_KEYS: &[&str] = &["host.name", "launcher", "cortex.task", "cortex.account", "flow"];
/// A label value is 1 to this many UTF-8 bytes.
pub const CHAT_LABEL_MAX_VALUE_BYTES: usize = 256;

/// A chat's labels, checked: key to value, ordered by key.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChatLabels(BTreeMap<String, String>);

impl ChatLabels {
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Why a `chat.start` `labels` is refused: `label_name_refused` (a key not on the list) or
/// `invalid_labels` (anything else). It names the key, never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatLabelsRefusal {
    pub code: &'static str,
    pub message: String,
    pub name: Option<String>,
}

fn labels_refused(code: &'static str, message: String, name: Option<&str>) -> ChatLabelsRefusal {
    ChatLabelsRefusal {
        code,
        message,
        name: name.map(str::to_owned),
    }
}

/// `chat.start` `labels`, checked. Absent, `null` or `{}` is no labels (`None`).
pub fn parse_chat_labels(v: Option<&Value>) -> Result<Option<ChatLabels>, ChatLabelsRefusal> {
    let obj = match v {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(o)) => o,
        Some(_) => {
            return Err(labels_refused(
                "invalid_labels",
                "labels must be an object of string to string.".into(),
                None,
            ))
        }
    };
    let mut out = BTreeMap::new();
    for (name, value) in obj {
        if !CHAT_LABEL_KEYS.contains(&name.as_str()) {
            let shown: String = name.chars().take(64).collect();
            let m = format!(
                "labels may not set {}; allowed: {}.",
                Value::String(shown.clone()),
                CHAT_LABEL_KEYS.join(", ")
            );
            return Err(labels_refused("label_name_refused", m, Some(&shown)));
        }
        let Some(value) = value.as_str() else {
            return Err(labels_refused(
                "invalid_labels",
                format!("label {name} must be a string."),
                Some(name),
            ));
        };
        if value.is_empty() {
            return Err(labels_refused(
                "invalid_labels",
                format!("label {name} may not be empty."),
                Some(name),
            ));
        }
        if value.len() > CHAT_LABEL_MAX_VALUE_BYTES {
            return Err(labels_refused(
                "invalid_labels",
                format!("label {name} is over {CHAT_LABEL_MAX_VALUE_BYTES} bytes."),
                Some(name),
            ));
        }
        if value.chars().any(char::is_control) {
            return Err(labels_refused(
                "invalid_labels",
                format!("label {name} may not contain a control character."),
                Some(name),
            ));
        }
        out.insert(name.clone(), value.to_owned());
    }
    if out.is_empty() {
        return Ok(None);
    }
    Ok(Some(ChatLabels(out)))
}

/// Tool output kept in an event: its head for reads, searches and fetches,
/// its tail for everything else (`tool.done` `outputKept` says which).
pub const MAX_TOOL_OUTPUT: usize = 16 * 1024;
/// A tool's `name` and `server` on `tool.started`, in characters.
pub const MAX_TOOL_NAME: usize = 64;
/// A tool's `subject` on `tool.started`, in characters (one line).
pub const MAX_TOOL_SUBJECT: usize = 300;
/// Attachments listed on one `tool.done` (their type and size, never their bytes).
pub const MAX_TOOL_ATTACHMENTS: usize = 20;
/// `tool.started` `variant`: a refinement of `kind`. A reader shows the
/// kind's default for a value it does not know.
pub const TOOL_VARIANTS: &[&str] = &[
    "list",
    "create",
    "glob",
    "web_search",
    "mcp",
    "agent",
    "plan",
    "question",
];
/// `tool.done` `status`. `denied`: a person or a rule said no and the call
/// did not run. `cancelled`: the call was still open when its turn was
/// interrupted.
pub const TOOL_STATUSES: &[&str] = &["completed", "failed", "denied", "cancelled"];
/// `tool.done` `outputKept`: which end of a longer output the event holds.
pub const OUTPUT_KEPT: &[&str] = &["head", "tail"];
/// A message sent to an agent (`chat.send` text).
pub const MAX_SEND_BYTES: usize = 64 * 1024;
/// How long a chat's events stay on the machine (D-C6).
pub const HISTORY_DAYS: u64 = 30;

/// A chat session id: 8..64 of `[A-Za-z0-9_-]`, so it fits a frame header
/// and a URL path segment untouched.
pub fn valid_session_id(s: &str) -> bool {
    (8..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// One CHAT frame (binary kind 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatFrame {
    pub gap: bool,
    pub ephemeral: bool,
    /// 0 = live; otherwise the `chat_attach` request this replays for.
    pub req: u32,
    pub session_id: String,
    /// Durable: the event's seq. Ephemeral: the last durable seq before it.
    pub seq: u64,
    /// One event as UTF-8 JSON (one line of NDJSON).
    pub payload: Vec<u8>,
}

impl ChatFrame {
    pub fn encode(&self) -> Result<Vec<u8>, EncodeError> {
        let flags = (if self.gap { FLAG_GAP } else { 0 }) | (if self.ephemeral { FLAG_EPHEMERAL } else { 0 });
        encode_raw(KIND_CHAT, flags, self.req, &self.session_id, self.seq, &self.payload)
    }

    /// Parse a CHAT frame, or `None` for anything else. Never panics.
    pub fn decode(buf: &[u8]) -> Option<ChatFrame> {
        let (kind, flags, req, session_id, seq, start) = parse_header(buf)?;
        if kind != KIND_CHAT || flags & !(FLAG_GAP | FLAG_EPHEMERAL) != 0 {
            return None;
        }
        Some(ChatFrame {
            gap: flags & FLAG_GAP != 0,
            ephemeral: flags & FLAG_EPHEMERAL != 0,
            req,
            session_id,
            seq,
            payload: buf[start..].to_vec(),
        })
    }
}

// ── the event model ─────────────────────────────────────────────────────

/// One chat event. Every event has `seq`, `at`, `sessionId`, and optionally
/// `turnId` and `agentPath` (a sub-agent's path, outermost first).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatEvent {
    /// 0 on an ephemeral event.
    pub seq: u64,
    pub at: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_path: Option<String>,
    #[serde(flatten)]
    pub body: ChatBody,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Location {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Diff {
    pub path: String,
    #[serde(default)]
    pub old_text: String,
    #[serde(default)]
    pub new_text: String,
    /// The first line of the change in the file (1-based), where the agent says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
}

/// Something other than text in a tool's result: what it is and how big,
/// never the bytes themselves.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub mime: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanEntry {
    pub text: String,
    /// `pending` | `in_progress` | `done`.
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub header: String,
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi: bool,
}

/// A needs-you item raised by a chat (`answerVia: session`, design §3.7):
/// a permission request, a multiple-choice question or a plan to approve.
/// It is answered by id (`chat.respond`), never by keystrokes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NeedsItem {
    pub id: String,
    /// `permission` | `question` | `plan`.
    pub kind: String,
    /// `normal` | `high` (high: Allow once / Deny only, a fresh step-up).
    pub risk: String,
    /// What the person may answer: `allow_once`, `allow_session`, `deny`,
    /// `answers`, `approve_plan`, `keep_planning`.
    pub options: Vec<String>,
    /// One plain line: "Run `npm test`", "Answer 2 questions", "Approve the plan".
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The high-risk class (`git_push`, `credentials`, … as needs
    /// RISK_CLASSES), when `risk` is `high`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_class: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<Question>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub path: String,
    /// `created` | `modified` | `deleted`.
    pub change: String,
    /// `tool` | `watch`.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_id: Option<String>,
}

/// `agent.ready`: what the agent CLI reported when it started.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentReady {
    /// The CLI's own version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The CLI's own name for its permission mode (Claude: `default`, `plan`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Where the CLI's credentials came from, in its own words (Claude: `none`, `ANTHROPIC_API_KEY`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_source: Option<String>,
    /// Each MCP server and its state at start, at most [`MAX_READY_LIST`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp: Vec<McpServerState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_count: Option<u64>,
    /// Helper agents it can start, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<String>>,
    /// Its plugins, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins: Option<Vec<String>>,
}

/// One MCP server in `agent.ready`. `status`: `connected` | `failed` |
/// `needs_auth` | `pending` | `disabled`, or another word a later CLI uses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerState {
    pub name: String,
    pub status: String,
}

/// The most entries `agent.ready` carries in each of its lists.
pub const MAX_READY_LIST: usize = 100;

/// Windows one `agent.limits` carries at most.
pub const MAX_LIMIT_WINDOWS: usize = 8;

/// One plan-limit window of `agent.limits`. Every field is optional: an
/// agent may report only some of them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitWindow {
    /// Share of the window used, 0–100 (not rounded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_pct: Option<f64>,
    /// When the window starts over, Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    /// The agent's word for it: `allowed`, `allowed_warning`, `rejected`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ChatBody {
    /// First event of every session (and of every resume of it).
    #[serde(rename = "session.opened", rename_all = "camelCase")]
    SessionOpened {
        plugin: String,
        cwd: String,
        mode: String,
        /// `api_key` | `cloud` | `subscription`.
        login: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The chat's MCP choice (`chat.start {mcp}`); absent: the CLI's own servers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mcp: Option<ChatMcp>,
        #[serde(default)]
        features: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resumed_from: Option<String>,
    },
    #[serde(rename = "message.user", rename_all = "camelCase")]
    MessageUser {
        message_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_msg_id: Option<String>,
        /// Sent while a turn ran: delivered when it ends.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        queued: bool,
    },
    /// Ephemeral (never logged): clients may drop it and wait for `message.done`.
    #[serde(rename = "message.delta", rename_all = "camelCase")]
    MessageDelta { message_id: String, text: String },
    #[serde(rename = "message.done", rename_all = "camelCase")]
    MessageDone { message_id: String, text: String },
    #[serde(rename = "thought.done", rename_all = "camelCase")]
    ThoughtDone {
        /// Empty when `redacted`.
        text: String,
        /// How long the agent thought, where its stream says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        /// The vendor hid this thought: there is no text to show.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        redacted: bool,
    },
    #[serde(rename = "tool.started", rename_all = "camelCase")]
    ToolStarted {
        tool_id: String,
        /// ACP kinds: read, edit, delete, move, search, execute, think, fetch, other.
        kind: String,
        title: String,
        #[serde(default)]
        input: Value,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        locations: Vec<Location>,
        /// The tool's own name ("Bash", "create_issue"), ≤ [`MAX_TOOL_NAME`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// The MCP server the tool belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server: Option<String>,
        /// The object of the call (the command, the path, the pattern, the
        /// address): one line, ≤ [`MAX_TOOL_SUBJECT`], masked. The reader
        /// writes the verb.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject: Option<String>,
        /// One of [`TOOL_VARIANTS`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        variant: Option<String>,
    },
    #[serde(rename = "tool.updated", rename_all = "camelCase")]
    ToolUpdated {
        tool_id: String,
        status: String,
        /// The latest tail of the call's output so far: it replaces the
        /// one before it, it is not appended.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<Diff>,
    },
    #[serde(rename = "tool.done", rename_all = "camelCase")]
    ToolDone {
        tool_id: String,
        /// One of [`TOOL_STATUSES`].
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i64>,
        /// The agent's own time for the call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        /// The size of the whole output, of which `output` is a part.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_bytes: Option<u64>,
        /// `head` | `tail`: set when `output` is a cut of a longer one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_kept: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<Attachment>,
        /// Matches or files found, where the agent gives a count.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_count: Option<u64>,
    },
    #[serde(rename = "plan.updated", rename_all = "camelCase")]
    PlanUpdated { entries: Vec<PlanEntry> },
    #[serde(rename = "needs.opened", rename_all = "camelCase")]
    NeedsOpened { item: NeedsItem },
    #[serde(rename = "needs.resolved", rename_all = "camelCase")]
    NeedsResolved {
        id: String,
        /// `answered` | `expired` | `cancelled`.
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        #[serde(default)]
        response: Value,
    },
    #[serde(rename = "files.changed", rename_all = "camelCase")]
    FilesChanged { files: Vec<FileChange> },
    #[serde(rename = "turn.started", rename_all = "camelCase")]
    TurnStarted {},
    #[serde(rename = "turn.done", rename_all = "camelCase")]
    TurnDone {
        /// completed, interrupted, failed.
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Value>,
    },
    #[serde(rename = "usage", rename_all = "camelCase")]
    Usage { usage: Value },
    /// The agent's own plan limits (Claude's `rate_limit_event`), every
    /// window it has reported in this chat, sent whole each time one changes.
    #[serde(rename = "agent.limits", rename_all = "camelCase")]
    AgentLimits {
        /// Window name as the agent gives it (`five_hour`, `seven_day`,
        /// `seven_day_opus`, …) → its state. At most [`MAX_LIMIT_WINDOWS`].
        windows: BTreeMap<String, LimitWindow>,
        /// Who measured it: `agent` (the agent CLI's own report).
        source: String,
    },
    #[serde(rename = "session.mode", rename_all = "camelCase")]
    SessionMode {
        mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    #[serde(rename = "session.handoff", rename_all = "camelCase")]
    SessionHandoff {
        /// `terminal` | `chat`.
        to: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane_id: Option<String>,
    },
    #[serde(rename = "session.closed", rename_all = "camelCase")]
    SessionClosed { reason: String },
    /// Ephemeral (never logged): a long tool is still running, so a client can
    /// tell a slow tool from an agent that stopped answering. At most one per
    /// 30 s per call; none after the call's `tool.done`.
    #[serde(rename = "tool.progress", rename_all = "camelCase")]
    ToolProgress {
        tool_id: String,
        tool: String,
        elapsed_ms: u64,
    },
    /// The agent CLI started and said what it runs with (Claude: `system/init`).
    /// Every field is optional: another agent CLI may fill fewer. Sent at each
    /// start of the CLI whose report differs from the last one.
    #[serde(rename = "agent.ready")]
    AgentReady(AgentReady),
    /// Something this version cannot show (CLI drift), or the runner's own
    /// note ("output was lost while the runner restarted"): a neutral row.
    #[serde(rename = "notice", rename_all = "camelCase")]
    Notice {
        code: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native: Option<String>,
    },
    /// Ephemeral (never logged): how full the main agent's context was at its
    /// latest request to the model. At most one per 30 s per chat, and the
    /// last of a turn always comes before its `turn.done`. Every field is
    /// optional: another agent CLI may fill fewer.
    #[serde(rename = "agent.context", rename_all = "camelCase")]
    AgentContext {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_write_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        /// (input + cache read + cache write) as a percentage of the model's
        /// context window, one decimal; left out until the window is known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_pct: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

impl ChatBody {
    /// The wire `type`.
    pub fn kind(&self) -> &'static str {
        match self {
            ChatBody::SessionOpened { .. } => "session.opened",
            ChatBody::MessageUser { .. } => "message.user",
            ChatBody::MessageDelta { .. } => "message.delta",
            ChatBody::MessageDone { .. } => "message.done",
            ChatBody::ThoughtDone { .. } => "thought.done",
            ChatBody::ToolStarted { .. } => "tool.started",
            ChatBody::ToolUpdated { .. } => "tool.updated",
            ChatBody::ToolDone { .. } => "tool.done",
            ChatBody::PlanUpdated { .. } => "plan.updated",
            ChatBody::NeedsOpened { .. } => "needs.opened",
            ChatBody::NeedsResolved { .. } => "needs.resolved",
            ChatBody::FilesChanged { .. } => "files.changed",
            ChatBody::TurnStarted {} => "turn.started",
            ChatBody::TurnDone { .. } => "turn.done",
            ChatBody::Usage { .. } => "usage",
            ChatBody::AgentLimits { .. } => "agent.limits",
            ChatBody::SessionMode { .. } => "session.mode",
            ChatBody::SessionHandoff { .. } => "session.handoff",
            ChatBody::SessionClosed { .. } => "session.closed",
            ChatBody::ToolProgress { .. } => "tool.progress",
            ChatBody::AgentReady(_) => "agent.ready",
            ChatBody::Notice { .. } => "notice",
            ChatBody::AgentContext { .. } => "agent.context",
        }
    }

    /// Ephemeral events are relayed live and never logged or replayed.
    pub fn ephemeral(&self) -> bool {
        matches!(
            self,
            ChatBody::MessageDelta { .. } | ChatBody::AgentContext { .. } | ChatBody::ToolProgress { .. }
        )
    }
}

/// Every event type, in the order of the table in docs/protocol.md.
pub const EVENT_TYPES: &[&str] = &[
    "session.opened",
    "message.user",
    "message.delta",
    "message.done",
    "thought.done",
    "tool.started",
    "tool.updated",
    "tool.done",
    "plan.updated",
    "needs.opened",
    "needs.resolved",
    "files.changed",
    "turn.started",
    "turn.done",
    "usage",
    "session.mode",
    "session.handoff",
    "session.closed",
    "notice",
    "tool.progress",
    "agent.context",
    "agent.ready",
    "agent.limits",
];

/// Parse one event (a CHAT payload line). Junk is `None`, never a panic.
pub fn parse_event(text: &str) -> Option<ChatEvent> {
    if text.len() > MAX_EVENT_BYTES + 4096 {
        return None;
    }
    let ev: ChatEvent = serde_json::from_str(text).ok()?;
    if !valid_session_id(&ev.session_id) {
        return None;
    }
    // Only a delta is ephemeral (seq 0); every other event has a seq.
    if ev.body.ephemeral() != (ev.seq == 0) {
        return None;
    }
    if let ChatBody::NeedsOpened { item } = &ev.body {
        let ok = ["permission", "question", "plan"].contains(&item.kind.as_str())
            && ["normal", "high"].contains(&item.risk.as_str())
            && item.options.iter().all(|o| RESPONSE_KINDS.contains(&o.as_str()));
        if !ok {
            return None;
        }
    }
    if let ChatBody::AgentLimits { windows, .. } = &ev.body {
        if windows.len() > MAX_LIMIT_WINDOWS {
            return None;
        }
    }
    Some(ev)
}

/// The answers a person may give a needs-you item (`chat.respond`).
pub const RESPONSE_KINDS: &[&str] = &[
    "allow_once",
    "allow_session",
    "deny",
    "answers",
    "approve_plan",
    "keep_planning",
];

#[cfg(test)]
mod tests {
    use super::*;

    // proof:chat-start-env/cse-proto
    #[test]
    fn labels_proof_launcher_labels_labels_proto_same_cases_as_web() {
        use serde_json::json;
        for k in CHAT_LABEL_KEYS {
            let v = json!({ *k: "x" });
            assert_eq!(parse_chat_labels(Some(&v)).unwrap().unwrap().get(k), Some("x"), "{k}");
        }
        for none in [None, Some(json!(null)), Some(json!({}))] {
            assert_eq!(parse_chat_labels(none.as_ref()), Ok(None));
        }
        let code = |v: Value| parse_chat_labels(Some(&v)).unwrap_err();
        let e = code(json!({"nope": "x"}));
        assert_eq!((e.code, e.name.as_deref()), ("label_name_refused", Some("nope")));
        for bad in [
            json!({"flow": ""}),
            json!({"flow": 1}),
            json!({"flow": null}),
            json!({"flow": "a\nb"}),
            json!({"flow": "a\u{7f}"}),
            json!({"flow": "x".repeat(257)}),
            json!([]),
            json!("s"),
        ] {
            assert_eq!(code(bad).code, "invalid_labels");
        }
        assert!(parse_chat_labels(Some(&json!({"flow": "x".repeat(256)}))).is_ok());
        let e = code(json!({"flow": "secret\n"}));
        assert!(!e.message.contains("secret"));
        let l = parse_chat_labels(Some(&json!({"launcher": "b", "flow": "a"})))
            .unwrap()
            .unwrap();
        assert_eq!(serde_json::to_string(&l).unwrap(), r#"{"flow":"a","launcher":"b"}"#);
    }

    #[test]
    fn chat_env_proof_cse_proto_same_rules_as_web_and_never_shows_a_value() {
        use serde_json::json;
        assert_eq!(FEATURE_CHAT_ENV, "chat_env");
        assert_eq!(FEATURE_CHAT_MODEL, "chat_model");
        // No env: absent, null, {}.
        assert_eq!(parse_chat_env(None), Ok(None));
        assert_eq!(parse_chat_env(Some(&Value::Null)), Ok(None));
        assert_eq!(parse_chat_env(Some(&json!({}))), Ok(None));
        let e = parse_chat_env(Some(
            &json!({"CLAUDE_CODE_OAUTH_TOKEN": "sk-planted-secret", "_X1": ""}),
        ))
        .unwrap()
        .unwrap();
        assert_eq!(e.names(), vec!["CLAUDE_CODE_OAUTH_TOKEN", "_X1"]);
        assert_eq!(e.iter().next(), Some(("CLAUDE_CODE_OAUTH_TOKEN", "sk-planted-secret")));
        // Debug shows names, never values.
        assert!(!format!("{e:?}").contains("planted"));
        let code = |v: Value| parse_chat_env(Some(&v)).unwrap_err();
        for name in [
            "PATH",
            "HOME",
            "SHELL",
            "USER",
            "NODE_OPTIONS",
            "BASH_ENV",
            "ENV",
            "PROMPT_COMMAND",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "X_PRELOAD",
        ] {
            let r = code(json!({ name: "v" }));
            assert_eq!((r.code, r.name.as_deref()), ("env_name_refused", Some(name)), "{name}");
        }
        for bad in ["lower", "1ABC", "A-B", "", &"A".repeat(65)] {
            assert_eq!(code(json!({ bad: "v" })).code, "invalid_env", "{bad}");
        }
        assert_eq!(code(json!(["A"])).code, "invalid_env");
        assert_eq!(code(json!("A=1")).code, "invalid_env");
        assert_eq!(code(json!({"A": 1})).name.as_deref(), Some("A"));
        assert_eq!(code(json!({"A": "x\0y"})).code, "invalid_env");
        // Limits: 16 variables, 8 KiB a value, 32 KiB in all.
        let many: serde_json::Map<String, Value> = (0..17).map(|i| (format!("V{i}"), json!("x"))).collect();
        assert_eq!(code(Value::Object(many)).code, "invalid_env");
        assert!(parse_chat_env(Some(&json!({"A": "x".repeat(CHAT_ENV_MAX_VALUE_BYTES)}))).is_ok());
        let big = code(json!({"A": format!("sk-planted{}", "x".repeat(CHAT_ENV_MAX_VALUE_BYTES))}));
        assert_eq!(big.name.as_deref(), Some("A"));
        let total: serde_json::Map<String, Value> =
            (0..5).map(|i| (format!("V{i}"), json!("x".repeat(7 * 1024)))).collect();
        assert_eq!(code(Value::Object(total)).code, "invalid_env");
        // No refusal ever carries a value.
        assert!(!big.message.contains("planted"));
    }

    #[test]
    fn frames_round_trip_and_refuse_junk() {
        let f = ChatFrame {
            gap: true,
            ephemeral: false,
            req: 3,
            session_id: "c-abcdefgh".into(),
            seq: 42,
            payload: br#"{"x":1}"#.to_vec(),
        };
        let enc = f.encode().unwrap();
        assert_eq!(enc[0], 4);
        assert_eq!(enc[1], 1);
        assert_eq!(ChatFrame::decode(&enc), Some(f.clone()));
        for i in 0..enc.len() {
            let _ = ChatFrame::decode(&enc[..i]);
        }
        // A CHAT frame is not a pane data frame, and the reverse.
        assert!(crate::DataFrame::decode(&enc).is_none());
        let pane = crate::codec::encode_parts(crate::DataKind::Output, false, 0, "w1:p1", 0, b"x").unwrap();
        assert!(ChatFrame::decode(&pane).is_none());
        // Unknown flag bits are refused.
        let mut bad = enc.clone();
        bad[1] = 0x04;
        assert!(ChatFrame::decode(&bad).is_none());
        let eph = ChatFrame {
            ephemeral: true,
            gap: false,
            ..f
        }
        .encode()
        .unwrap();
        assert_eq!(eph[1], 2);
        assert!(ChatFrame::decode(&eph).unwrap().ephemeral);
    }

    #[test]
    fn session_ids() {
        assert!(valid_session_id("c-0123abcd"));
        assert!(valid_session_id(&"a".repeat(64)));
        for bad in ["", "short", "has space x", "w1:p1-long", "é-abcdefgh", &"a".repeat(65)] {
            assert!(!valid_session_id(bad), "{bad}");
        }
    }

    #[test]
    fn every_body_names_its_type() {
        let b = ChatBody::TurnStarted {};
        let v = serde_json::to_value(ChatEvent {
            seq: 1,
            at: "t".into(),
            session_id: "c-abcdefgh".into(),
            turn_id: Some("t1".into()),
            agent_path: None,
            body: b.clone(),
        })
        .unwrap();
        assert_eq!(v["type"], b.kind());
        assert!(EVENT_TYPES.contains(&b.kind()));
        assert_eq!(v["turnId"], "t1");
        assert!(parse_event(&v.to_string()).is_some());
        assert!(parse_event(r#"{"seq":1,"at":"t","sessionId":"c-abcdefgh","type":"nope"}"#).is_none());
        assert!(parse_event("not json").is_none());
    }
}
