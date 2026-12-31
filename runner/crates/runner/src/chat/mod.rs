//! The structured-session host: agent chat (docs/design/agent-chat.md §3,
//! docs/protocol.md "Agent chat").
//!
//! A chat session drives an agent CLI in its structured mode as a holder
//! **pipe child** (so a runner restart or self-update never kills a chat
//! mid-turn), translates its stdout with the plugin's translator into the
//! normalised event model, masks every event, numbers it and appends it to
//! the session's log, and relays it to whoever watches as CHAT frames.
//!
//! Decisions (permission requests, questions, plans) arrive through the
//! plugin's held hooks, tagged with the chat (`TMUXEDO_CHAT_ID`), become
//! needs-you items (`answerVia: session`) and are answered by id with
//! `chat.respond`: exact, never keystrokes; an item that is gone answers
//! `stale`.
//!
//! One driver per agent session: `chat.handoff` moves the same session to a
//! terminal pane (`claude --resume <id>`) and back.
//!
//! The runner API methods (`chat.*`) are the surface for the gateway, web's
//! REST twin (`/api/v1/machines/{id}/chats…`) and the Phase 18 headless
//! task API.

pub mod acp;
pub mod claude;
pub mod codex;
pub mod files;
pub mod log;
pub mod mask;
pub mod mcp;
pub mod mirror;
pub mod transcript;

use crate::api::{err, respond, ApiErr, ApiResult, ReplyTo};
use crate::daemon::Daemon;
use crate::local::LocalReq;
use crate::plugin::manifest::{ChatSection, AUTO_APPROVE};
use crate::plugin::{merge_resource_attrs, AgentPlugin, RESOURCE_ATTRS_ENV};
use crate::util::iso_now;
use log::EventLog;
use mask::Masker;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tmuxedo_protocol::chat::{
    valid_session_id, ChatBody, ChatEvent, ChatFrame, NeedsItem, MAX_EVENT_BYTES, MAX_SEND_BYTES,
};
use tmuxedo_protocol::frames::RunnerFrame;
use tokio_tungstenite::tungstenite::Message;

/// An idle chat nobody watches parks after this (design §5.3).
pub const PARK_AFTER: Duration = Duration::from_secs(30 * 60);
/// Why a subscription login may not run unattended (D-C4 "guarded (b)", 2026-10-10).
const UNATTENDED_WHY: &str = "On a Claude subscription login, runs with nobody watching need an API key \
     (ANTHROPIC_API_KEY or CLAUDE_CODE_OAUTH_TOKEN in Settings → Secrets).";
/// A chat nobody watches for this long is unattended (a page reload or a reconnect is not).
pub const UNWATCHED_GRACE: Duration = Duration::from_secs(60);
/// A stdout line longer than this is dropped (with a notice).
const MAX_LINE: usize = 16 * 1024 * 1024;
/// How long a held decision waits (the hook's own timeout is 600 s).
const HOLD: Duration = Duration::from_secs(540);
/// Replayed events per `chat.read` call at most.
const READ_MAX: usize = 1000;
/// `clientMsgId`s remembered per session (a resent message is not sent twice).
const RECENT_IDS: usize = 256;
/// A json-rpc child that has not opened its conversation after this is stopped.
const RPC_HANDSHAKE: Duration = Duration::from_secs(30);
/// A json-rpc child that has not ended an interrupted turn after this is stopped.
const RPC_INTERRUPT: Duration = Duration::from_secs(10);
/// The transport whose child is asked and answers on its stdio (Codex's app-server).
const JSON_RPC: &str = "json-rpc";
/// The Agent Client Protocol: also asked and answered on stdio, by the generic translator.
const ACP: &str = "acp";

/// Call the same method of whichever stdio translator the session uses
/// (`acp` for an ACP agent, `cx` for Codex's app-server): both keep one contract.
macro_rules! rpc_eng {
    ($meta:expr, $($call:tt)+) => {
        if $meta.engine == ACP {
            $meta.acp.$($call)+
        } else {
            $meta.cx.$($call)+
        }
    };
}

/// Names a chat's own env may not set, on top of the protocol's deny list: the runner's
/// own variables for that chat (its id and the socket its hooks call back on).
const CHAT_ENV_RESERVED: &[&str] = &[
    "TMUXEDO_CHAT_ID",
    "TMUXEDO_SOCKET_PATH",
    "AIMUX_CHAT_ID",
    "AIMUX_SOCKET_PATH",
];

/// The params `chat.start` reads. Any other is refused `unknown_field` with its name, so a
/// caller built for a newer runner fails loudly instead of getting the old behaviour.
const CHAT_START_FIELDS: &[&str] = &[
    "agent",
    "cwd",
    "mode",
    "model",
    "mcp",
    "text",
    "title",
    "client_msg_id",
    "by",
    "fresh_stepup",
    "env",
    "labels",
];

/// Take [`RESOURCE_ATTRS_ENV`] out of a settings document's `env`: a CLI applies that block
/// over its own environment, which would hide the chat's labels set there.
fn take_settings_resource_attrs(doc: &mut Value) -> Option<String> {
    let v = doc.get_mut("env")?.as_object_mut()?.remove(RESOURCE_ATTRS_ENV)?;
    v.as_str().map(str::to_owned)
}

/// Set a chat's caller-given env on top of `env` (it wins over the machine's settings).
fn overlay_own_env(env: &mut BTreeMap<String, String>, own: &tmuxedo_protocol::chat::ChatEnv) {
    for (k, v) in own.iter() {
        env.insert(k.to_owned(), v.to_owned());
    }
}

/// The session record on disk (`meta.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Meta {
    pub id: String,
    pub plugin: String,
    pub cwd: String,
    pub mode: String,
    /// The model the chat asked for (`chat.start` / `chat.model`), passed to
    /// the plugin's `model_flag`. Empty: the CLI's default.
    #[serde(default)]
    pub model: String,
    /// The chat's MCP choice (`chat.start {mcp}`), applied at every start of its CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<tmuxedo_protocol::chat::ChatMcp>,
    pub login: String,
    pub title: String,
    pub created_at: String,
    pub last_at: String,
    pub preview: String,
    /// Who wrote the message `preview` is cut from: `agent` | `you`. Empty
    /// for a record written before this was kept (the summary then omits
    /// `previewBy`, and a client draws the preview as the agent's).
    pub preview_by: String,
    /// The CLI's own session id (Claude: a UUID given with `--session-id`).
    pub vendor_session: String,
    /// The CLI has recorded the session (later starts use `resume`).
    pub started: bool,
    /// Holder incarnation (`chat-<id>-<n>`).
    pub incarnation: u32,
    /// `idle` | `working` | `needs_you` | `parked` | `terminal` | `closed`.
    pub status: String,
    /// Stdout offset (in this incarnation) after the last line handled.
    pub offset: u64,
    #[serde(default)]
    pub turn: Option<String>,
    #[serde(default)]
    pub turns: u64,
    /// The pane the session continues in after a handoff to the terminal.
    #[serde(default)]
    pub pane_id: Option<String>,
    /// Needs-you items open when this was written (closed as `expired`
    /// after a runner restart: their hooks went with the old runner).
    #[serde(default)]
    pub open_needs: Vec<String>,
    #[serde(default)]
    pub tr: claude::TState,
    /// The chat transport when it is not stream-json (`json-rpc`); set at each start.
    #[serde(default)]
    pub engine: String,
    /// The json-rpc translator's state (Codex's app-server).
    #[serde(default)]
    pub cx: codex::CState,
    /// The ACP translator's state (any agent with `transport = "acp"`).
    #[serde(default)]
    pub acp: acp::AState,
    /// The agent's own transcript of `vendor_session` (`[chat] transcript`), when known:
    /// turns taken in the terminal are read from it.
    #[serde(default)]
    pub transcript: String,
    /// How much of `transcript` the chat has shown or written itself.
    #[serde(default)]
    pub transcript_read: u64,
    /// The pane whose turn this chat shows until it ends ("Open as chat" mid-turn).
    #[serde(default)]
    pub handoff_from: Option<String>,
    /// The translator's state for the transcript (a turn read in two parts).
    #[serde(default)]
    pub import_tr: claude::TState,
    /// The isolation its agent runs under (an agent task's, crate::isolation); empty: none.
    /// Every start of the agent goes through that wrapper, and it never moves to a terminal.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub isolation: String,
    /// The names of the env its caller gave it at `chat.start` (plan chat-start-env).
    /// Names only: the values live in [`Session::own_env`], in memory, never on disk.
    /// A chat with names here and no values (the runner restarted) does not start again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_names: Vec<String>,
    /// Its labels (`chat.start` `labels`, plan launcher-labels): not secret, so kept here and
    /// given to the agent in [`RESOURCE_ATTRS_ENV`] at every start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<tmuxedo_protocol::chat::ChatLabels>,
}

pub(crate) struct OpenNeed {
    pub item: NeedsItem,
    pub native: Value,
    pub reply: Option<ReplyTo>,
    pub deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    Park,
    Close,
    Handoff,
}

pub(crate) struct Session {
    pub meta: Meta,
    pub log: EventLog,
    pub masker: Masker,
    dir: PathBuf,
    buf: Vec<u8>,
    /// Offset after the last stdout byte received in this incarnation.
    recv_end: u64,
    /// Drop bytes up to the next newline (after a gap or an oversized line).
    resync: bool,
    pub alive: bool,
    /// The agent child's pid (0 = not known): its hooks must come from below it (crate::ancestry).
    pub pid: u32,
    pub attached: bool,
    /// What the scope's add-ons did at the last start (crate::addon_gen::for_chat):
    /// their `report.json` rows, shown as `addons` on chat.get.
    pub addons: Vec<Value>,
    pub needs: BTreeMap<String, OpenNeed>,
    queue: VecDeque<String>,
    idle_since: Instant,
    recent: VecDeque<(String, u64)>,
    stopping: Option<Stop>,
    /// A `chat.handoff` waiting for the agent to stop.
    pending: Option<ReplyTo>,
    /// Restore `mode` after the current turn (a change asked for mid-turn).
    mode_after_turn: bool,
    /// Restart on `meta.model` after the current turn (a model change asked for mid-turn).
    model_after_turn: bool,
    /// Since when nobody watches (None while someone does): unattended after [`UNWATCHED_GRACE`].
    unwatched_since: Option<Instant>,
    /// Hook calls from this chat's agent (diagnostics: the CLI's hooks reach the runner).
    hooks_seen: u64,
    /// What Auto-approve let through in the current turn (audited at its end).
    auto_approved: Vec<String>,
    /// The work folder's git status when the current turn started (the
    /// turn-end scan finds files a shell command wrote), if it is a repo.
    scan_base: Option<files::Snapshot>,
    /// Paths (relative to the work folder) tool events reported this turn.
    turn_files: BTreeSet<String>,
    /// A json-rpc child must have answered by then (what it was asked: `start` | `stop`).
    rpc_deadline: Option<(Instant, &'static str)>,
    /// The agent's last finished message, masked (a headless task's result).
    pub last_reply: String,
    /// The turn [`Self::last_reply`] ended (the digest's turn link; memory only).
    pub last_reply_turn: Option<String>,
    /// Which agent status events also went to the machine event log, and when (mirror.rs).
    mirror: mirror::Mirror,
    /// The env its caller gave it at `chat.start` (plan chat-start-env): set on this chat's
    /// agent process and nothing else, kept in memory while the chat is open (a wake or a
    /// restart of its agent needs it again), dropped when it closes. Never saved.
    own_env: Option<tmuxedo_protocol::chat::ChatEnv>,
}

impl Session {
    /// Driven over JSON-RPC (requests both ways on stdio) rather than stream-json and hooks.
    fn rpc(&self) -> bool {
        self.meta.engine == JSON_RPC || self.meta.engine == ACP
    }
    fn hid(&self) -> String {
        format!("chat-{}-{}", self.meta.id, self.meta.incarnation)
    }
    /// The log's source offset for a stdout line ending at `end`.
    fn src(&self, end: u64) -> u64 {
        (u64::from(self.meta.incarnation) << 40) | (end & ((1 << 40) - 1))
    }
    pub(crate) fn status(&self) -> &'static str {
        match self.meta.status.as_str() {
            "closed" => "closed",
            "terminal" => "terminal",
            _ if !self.needs.is_empty() => "needs_you",
            _ if self.meta.turn.is_some() => "working",
            _ if self.alive => "idle",
            _ => "parked",
        }
    }
    fn save(&mut self) {
        self.meta.status = self.status().into();
        self.meta.open_needs = self.needs.keys().cloned().collect();
        if let Ok(b) = serde_json::to_vec_pretty(&self.meta) {
            if let Err(e) = crate::config::write_private(&self.dir.join("meta.json"), &b) {
                crate::log!("chat {}: saving meta: {e}", self.meta.id);
            }
        }
    }
    fn info(&self) -> Value {
        let m = &self.meta;
        let mut v = json!({
            "id": m.id, "plugin": m.plugin, "cwd": m.cwd, "mode": m.mode, "login": m.login,
            "title": m.title, "status": self.status(), "createdAt": m.created_at, "lastAt": m.last_at,
            "preview": m.preview, "firstSeq": self.log.first_seq, "lastSeq": self.log.last_seq,
            "needs": self.needs.len(), "queued": self.queue.len(), "paneId": m.pane_id,
            "vendorSessionId": m.vendor_session,
            "model": m.tr.model.clone().or_else(|| Some(m.model.clone()).filter(|x| !x.is_empty())),
            "hooksSeen": self.hooks_seen,
        });
        if let Some(mcp) = &m.mcp {
            v["mcp"] = json!(mcp);
        }
        if !self.addons.is_empty() {
            v["addons"] = json!(self.addons);
        }
        // The chat's latest plan limits, as its last `agent.limits` said.
        if !m.tr.limits.is_empty() {
            v["limits"] = json!({ "windows": m.tr.limits, "source": "agent" });
        }
        // Additive: only the two known writers are ever sent; a record from
        // before `preview_by` was kept sends nothing.
        if matches!(m.preview_by.as_str(), "agent" | "you") {
            v["previewBy"] = json!(m.preview_by);
        }
        v
    }
}

/// Every chat on this machine.
pub struct Chats {
    dir: PathBuf,
    pub(crate) sessions: BTreeMap<String, Session>,
    /// Web's policy: may a subscription login chat? (admins only by default;
    /// unknown until the first `config` = no).
    pub subscription_allowed: bool,
    /// Web's policy: may this machine's owner turn on Auto-approve? (an admin
    /// may forbid it; unknown until the first `config` = no).
    pub auto_approve_allowed: bool,
    /// Web's policy (D-C4 "guarded (b)", 2026-10-10): may this machine's owner run
    /// a subscription login unattended (Auto-approve with nobody watching; later
    /// headless and scheduled runs)? Admins yes; everyone else needs an API key.
    /// Absent from an older web = allowed (that web had no such rule).
    pub unattended_allowed: bool,
    /// How long a chat may go unwatched (a reload, a reconnect) before it counts as unattended.
    pub unwatched_grace: Duration,
    pub park_after: Duration,
    last_prune: Option<Instant>,
}

fn uuid_v4() -> String {
    let mut b = crate::util::random_bytes(16);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn new_session_id() -> String {
    format!("c-{}", &crate::util::random_id()[..20])
}

/// The first line of a text, one line, cut (a preview or a title).
fn preview(t: &str, max: usize) -> String {
    let flat: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
    claude::cut(&flat, max)
}

/// Who wrote a previewed message (the summary's `previewBy`).
fn preview_by(kind: &str) -> &'static str {
    match kind {
        "message.user" => "you",
        _ => "agent",
    }
}

/// Make a serialized event fit [`MAX_EVENT_BYTES`]: halve the longest
/// string until it does, and say so.
fn fit(v: &mut Value) {
    for _ in 0..40 {
        let len = serde_json::to_vec(v).map(|b| b.len()).unwrap_or(0);
        if len <= MAX_EVENT_BYTES {
            return;
        }
        fn longest(v: &mut Value) -> Option<&mut String> {
            let mut best: Option<&mut String> = None;
            let mut stack: Vec<&mut Value> = vec![v];
            while let Some(x) = stack.pop() {
                match x {
                    Value::String(s) => {
                        if best.as_ref().is_none_or(|b| s.len() > b.len()) {
                            best = Some(s);
                        }
                    }
                    Value::Array(a) => stack.extend(a.iter_mut()),
                    Value::Object(o) => stack.extend(o.values_mut()),
                    _ => {}
                }
            }
            best
        }
        match longest(v) {
            Some(s) if s.len() > 64 => {
                let keep = s.len() / 2;
                *s = claude::cut(s, keep);
            }
            _ => return,
        }
        v["truncated"] = json!(true);
    }
}

fn str_param<'a>(p: &'a Value, k: &str) -> Option<&'a str> {
    p.get(k).and_then(Value::as_str)
}

impl Chats {
    /// Load every session record under `dir` (`<state>/chat`).
    pub fn load(dir: &Path, park_after: Duration) -> Chats {
        let mut c = Chats {
            dir: dir.to_path_buf(),
            sessions: BTreeMap::new(),
            subscription_allowed: false,
            auto_approve_allowed: false,
            unattended_allowed: true,
            unwatched_grace: UNWATCHED_GRACE,
            park_after,
            last_prune: None,
        };
        let Ok(rd) = std::fs::read_dir(dir) else { return c };
        for e in rd.flatten() {
            let d = e.path();
            let Some(id) = d.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            if !valid_session_id(&id) {
                continue;
            }
            let Some(meta) = std::fs::read(d.join("meta.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Meta>(&b).ok())
                .filter(|m| m.id == id)
            else {
                continue;
            };
            let log = EventLog::open(&d);
            c.sessions.insert(id, Session::new(meta, log, d));
        }
        c
    }

    fn session_dir(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }
}

impl Session {
    fn new(meta: Meta, log: EventLog, dir: PathBuf) -> Session {
        Session {
            meta,
            log,
            masker: Masker::default(),
            dir,
            buf: vec![],
            recv_end: 0,
            resync: false,
            alive: false,
            pid: 0,
            attached: false,
            addons: vec![],
            needs: BTreeMap::new(),
            queue: VecDeque::new(),
            idle_since: Instant::now(),
            recent: VecDeque::new(),
            stopping: None,
            pending: None,
            mode_after_turn: false,
            model_after_turn: false,
            unwatched_since: Some(Instant::now()),
            own_env: None,
            hooks_seen: 0,
            auto_approved: vec![],
            scan_base: None,
            turn_files: BTreeSet::new(),
            rpc_deadline: None,
            last_reply: String::new(),
            last_reply_turn: None,
            mirror: mirror::Mirror::default(),
        }
    }
}

// ── the host, on the daemon ─────────────────────────────────────────────

/// At most this many models in a `chat.models` agent's `seen`.
const MODELS_SEEN_MAX: usize = 20;

/// Method names (for docs, the gateway's read-only table and web's method table).
pub const METHODS: &[&str] = &[
    "chat.start",
    "chat.list",
    "chat.get",
    "chat.read",
    "chat.send",
    "chat.interrupt",
    "chat.mode",
    "chat.model",
    "chat.models",
    "chat.respond",
    "chat.handoff",
    "chat.close",
    "chat.file",
];

impl Daemon {
    fn chat_mut(&mut self, p: &Value) -> Result<&mut Session, ApiErr> {
        let id = str_param(p, "session_id").ok_or_else(|| err("invalid_params", "session_id is required"))?;
        self.chats
            .sessions
            .get_mut(id)
            .ok_or_else(|| err("chat_not_found", format!("no chat {id}")))
    }

    fn chat_plugin(&self, id: &str) -> Result<std::sync::Arc<dyn AgentPlugin>, ApiErr> {
        let p = self
            .plugins
            .get(id)
            .filter(|_| self.plugins.enabled(id))
            .ok_or_else(|| err("unknown_agent_kind", format!("no enabled agent plugin {id}")))?;
        if p.manifest().chat.is_none() {
            return Err(err(
                "chat_not_supported",
                format!("{} has no chat mode; use the terminal", p.manifest().name),
            ));
        }
        Ok(p)
    }

    /// The structured mode needs a new enough agent CLI (`chat.min_agent`): an older one gets
    /// no chat and no "Open as chat", and whoever asks is told why. A version that could not
    /// be read is not refused (design §8.4: an untested version still chats).
    fn chat_agent_ok(&self, plugin: &dyn AgentPlugin) -> Result<(), ApiErr> {
        let min = plugin
            .manifest()
            .chat
            .as_ref()
            .map(|c| c.min_agent.as_str())
            .unwrap_or("");
        let have = self.wire.agent_versions.get(plugin.id()).cloned().flatten();
        match agent_too_old(have.as_deref(), min) {
            true => Err(err(
                "chat_agent_too_old",
                format!(
                    "Chat needs {} {min} or newer; this machine has {}. Update it, or use the terminal.",
                    plugin.manifest().name,
                    have.unwrap_or_default()
                ),
            )),
            false => Ok(()),
        }
    }

    /// The environment a chat child gets on top of the holder's own.
    /// The setup profile's telemetry env is set after the scrub: the runner sets
    /// it, and [`Daemon::chat_keep_env`] carries it past the holder's.
    fn chat_env(
        &self,
        sid: &str,
        plugin: &dyn AgentPlugin,
        own: Option<&tmuxedo_protocol::chat::ChatEnv>,
    ) -> std::collections::BTreeMap<String, String> {
        let sock = self.opts.runner_socket.to_string_lossy().into_owned();
        let mut env = std::collections::BTreeMap::new();
        env.insert("TMUXEDO_CHAT_ID".to_string(), sid.to_string());
        env.insert("TMUXEDO_SOCKET_PATH".to_string(), sock);
        for (k, v) in &self.launch.effective_shell().env {
            env.entry(k.clone()).or_insert_with(|| v.clone());
        }
        // where its programs are found: runner.toml [sessions] (the holder's own PATH under launchd or systemd
        // is bare, so an agent found no gh or Homebrew tool); env the machine's shell settings set wins
        if let Some(p) = crate::agent_path::for_session(&self.opts.sessions) {
            env.entry("PATH".to_string()).or_insert(p);
        }
        env.retain(|k, _| !plugin.scrubs(k));
        env.extend(self.chat_telemetry_env(plugin, own));
        env
    }

    /// The telemetry env of a chat of `plugin`: none on a holder that would
    /// drop part of it, and none when the chat's own env names a collector or
    /// switch of its own.
    fn chat_telemetry_env(
        &self,
        plugin: &dyn AgentPlugin,
        own: Option<&tmuxedo_protocol::chat::ChatEnv>,
    ) -> std::collections::BTreeMap<String, String> {
        let theirs = plugin
            .manifest()
            .usage
            .as_ref()
            .and_then(|u| u.source("otlp")?.otlp.as_ref())
            .is_some_and(|o| {
                own.iter()
                    .flat_map(|e| e.iter())
                    .any(|(k, _)| o.own_env.iter().any(|n| n == k))
            });
        if theirs || !self.chat_env_supported() {
            return Default::default();
        }
        self.plugins.telemetry_env_for(plugin.id()).unwrap_or_default()
    }

    /// The names a chat child's holder must not scrub: the caller's own and the
    /// runner's telemetry env (`CLAUDE_CODE_ENABLE_TELEMETRY`).
    fn chat_keep_env(&self, plugin: &dyn AgentPlugin, own: Option<&tmuxedo_protocol::chat::ChatEnv>) -> Vec<String> {
        let mut keep: std::collections::BTreeSet<String> = self
            .chat_telemetry_env(plugin, own)
            .into_keys()
            .filter(|k| plugin.scrubs(k))
            .collect();
        keep.extend(own.iter().flat_map(|o| o.names()).map(str::to_owned));
        keep.into_iter().collect()
    }

    /// Does this runner set a chat's own env on its process? Its holder must keep the
    /// caller-given names it would otherwise scrub (`CLAUDE_CODE_OAUTH_TOKEN`): an older
    /// holder drops them, and the chat would run on the machine's login without a word.
    pub(crate) fn chat_env_supported(&self) -> bool {
        self.holder
            .features
            .iter()
            .any(|f| f == tmuxedo_holder::wire::FEATURE_KEEP_ENV)
    }

    /// Drop a chat's own env: its values leave memory and the machine's mask set.
    fn chat_env_forget(&mut self, sid: &str) {
        let Some(own) = self.chats.sessions.get_mut(sid).and_then(|s| s.own_env.take()) else {
            return;
        };
        for n in own.names() {
            self.secrets
                .remove(crate::secrets::Source::ChatEnv, &format!("{sid}/{n}"));
        }
    }

    /// Which login a chat child would use: the first `chat.login_env` kind
    /// with a non-empty variable, else `subscription`.
    fn chat_login(&self, plugin: &dyn AgentPlugin, env: &std::collections::BTreeMap<String, String>) -> String {
        let Some(c) = &plugin.manifest().chat else {
            return "subscription".into();
        };
        let set = |k: &str| {
            env.get(k)
                .cloned()
                .or_else(|| std::env::var(k).ok())
                .is_some_and(|v| !v.trim().is_empty() && v != "0")
        };
        for kind in ["api_key", "cloud"] {
            if c.login_env.get(kind).is_some_and(|names| names.iter().any(|n| set(n))) {
                return kind.into();
            }
        }
        "subscription".into()
    }

    /// Per-login-kind gate (D-C4): a kind in `chat.logins`, or a subscription
    /// login when web's policy allows it for this machine's owner.
    fn chat_login_allowed(&self, plugin: &dyn AgentPlugin, login: &str) -> Result<(), ApiErr> {
        let c = plugin.manifest().chat.as_ref().expect("checked");
        if c.logins.iter().any(|l| l == login) || (login == "subscription" && self.chats.subscription_allowed) {
            return Ok(());
        }
        Err(err(
            "chat_login_not_allowed",
            format!(
                "Chat with {} on a {} login is not available for this account. Use the terminal instead: \
                 its permission prompts still come to you as buttons. (An API-key login can chat.)",
                plugin.manifest().name,
                if login == "subscription" { "subscription" } else { login }
            ),
        ))
    }

    pub(crate) async fn chat_apply_policy(&mut self, v: &Value) {
        if let Some(s) = v.get("subscription").and_then(Value::as_str) {
            let allow = s == "allow";
            if allow != self.chats.subscription_allowed {
                crate::log!(
                    "chat policy: subscription chat {}",
                    if allow { "allowed" } else { "not allowed" }
                );
            }
            self.chats.subscription_allowed = allow;
        }
        // Unattended runs on a subscription login (D-C4 guarded (b)): absent (an older web) = allowed.
        self.chats.unattended_allowed = v.get("unattended").and_then(Value::as_str) != Some("deny");
        // Absent (an older web) = not allowed: Auto-approve is opt-in on both sides.
        let allow = v.get("autoApprove").and_then(Value::as_str) == Some("allow");
        if allow != self.chats.auto_approve_allowed {
            crate::log!(
                "chat policy: Auto-approve {}",
                if allow { "allowed" } else { "not allowed" }
            );
        }
        self.chats.auto_approve_allowed = allow;
        // The subscription policy decides which panes may open as a chat.
        self.chat_offers_changed().await;
        if !allow {
            // Forbidden now: every chat in Auto-approve goes back to "Ask first" (at its next turn if busy).
            let on: Vec<String> = self
                .chats
                .sessions
                .values()
                .filter(|s| s.meta.mode == AUTO_APPROVE && s.meta.status != "closed")
                .map(|s| s.meta.id.clone())
                .collect();
            for sid in on {
                self.chat_set_mode(&sid, "ask_first").await;
                self.chat_notice(
                    &sid,
                    "auto_approve_off",
                    "Auto-approve was turned off for this account by an admin. The agent asks before it acts again."
                        .into(),
                )
                .await;
                self.chat_save(&sid);
            }
        }
    }

    /// The chat hook settings: the plugin's hooks plus `chat.hooks`, in
    /// Auto-approve the guard (`hook --guard` on every tool), and tmuxedo's OTLP env.
    fn chat_settings_doc(&self, plugin: &dyn AgentPlugin, auto: bool) -> Value {
        let mut v = plugin
            .hook_settings(&self.opts.hook_exe)
            .unwrap_or_else(|| json!({ "hooks": {} }));
        let command = format!(
            "{} hook{}",
            crate::plugin::sh_quote(&self.opts.hook_exe.to_string_lossy()),
            if plugin.id() == crate::plugin::DEFAULT_PLUGIN {
                String::new()
            } else {
                format!(" --plugin {}", plugin.id())
            }
        );
        for r in &plugin.manifest().chat.as_ref().expect("checked").hooks {
            let mut hk = json!({ "type": "command", "command": command });
            if let Some(t) = r.timeout {
                hk["timeout"] = json!(t);
            }
            let mut entry = json!({ "hooks": [hk] });
            if let Some(m) = &r.matcher {
                entry["matcher"] = json!(m);
            }
            let list = v["hooks"][&r.event].as_array().cloned().unwrap_or_default();
            let mut list = list;
            list.push(entry);
            v["hooks"][&r.event] = Value::Array(list);
        }
        if auto {
            // No matcher: every tool. PreToolUse still runs in the CLI's bypass mode, and a
            // deny there stops the call; the guard fails closed when the runner cannot answer.
            let guard = json!({ "hooks": [{
                "type": "command",
                "command": format!("{} hook --guard", crate::plugin::sh_quote(&self.opts.hook_exe.to_string_lossy())),
                "timeout": 30,
            }] });
            let mut list = v["hooks"]["PreToolUse"].as_array().cloned().unwrap_or_default();
            list.insert(0, guard);
            v["hooks"]["PreToolUse"] = Value::Array(list);
        }
        // Tokens and cost through the local OTLP receiver, as for a pane (crate::usage::otlp).
        if let Some(env) = self.plugins.otlp_env_for(plugin.id()) {
            v["env"] = Value::Object(env);
        }
        v
    }

    /// Write the chat hook settings `v`. `scope`: the add-on scope they
    /// were built with (its directory name), so chats in two projects never
    /// share one file.
    fn chat_settings(&self, plugin: &dyn AgentPlugin, auto: bool, scope: &str, v: &Value) -> Result<PathBuf, ApiErr> {
        let path = self.opts.state_dir.join(format!(
            "{}-chat-settings{}{}.json",
            plugin.id(),
            if auto { "-auto" } else { "" },
            if scope.is_empty() {
                String::new()
            } else {
                format!("-{scope}")
            }
        ));
        let bytes = serde_json::to_vec_pretty(v).map_err(|e| err("internal", e.to_string()))?;
        crate::config::write_private(&path, &bytes).map_err(|e| err("internal", e))?;
        Ok(path)
    }

    /// The add-ons a pane started in `cwd` gets, built for this chat
    /// (crate::addon_gen::for_chat): `settings` is the chat's own hook
    /// settings (None: it passes none) and `env` what the chat already sets;
    /// either wins over an add-on (D-AO2). Returns the scope's directory name.
    fn chat_addons(
        &self,
        plugin: &dyn AgentPlugin,
        cwd: &Path,
        settings: Option<&Value>,
        env: &BTreeMap<String, String>,
    ) -> Option<(String, crate::addon_gen::ForChat)> {
        let (dir, items) = crate::plugin_gen::chat_scope(&self.opts.state_dir, plugin.id(), cwd)?;
        if items.is_empty() {
            return None;
        }
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let mut host =
            crate::addon_gen::AgentHost::of(plugin.id(), &self.opts.state_dir, &self.opts.hook_exe, home.as_deref());
        host.settings = settings.map(Value::to_string);
        // The chat's variables (its ids, strict MCP's) and the settings' own
        // (tmuxedo's OTLP), never the person's shell: an add-on sets over
        // that, as in a pane.
        let ours = settings
            .and_then(|v| v["env"].as_object())
            .into_iter()
            .flat_map(|m| m.keys());
        host.env = env
            .keys()
            .filter(|k| {
                !self.launch.effective_shell().env.contains_key(*k)
                    || k.starts_with("TMUXEDO_")
                    || k.starts_with("AIMUX_")
            })
            .chain(ours)
            .cloned()
            .collect();
        let refs: Vec<&tmuxedo_protocol::plugin_set::PluginSetItem> = items.iter().collect();
        let hash = dir.file_name()?.to_string_lossy().into_owned();
        let built =
            crate::addon_gen::for_chat(plugin.id(), &refs, &host, &self.opts.hook_exe, &dir, settings.is_some());
        Some((hash, built))
    }

    /// Start (or resume) the session's structured child in the holder.
    async fn chat_spawn(&mut self, sid: &str) -> Result<(), ApiErr> {
        let (plugin_id, resume, vendor, cwd, mode, model, mcp, transcript, labels) = {
            let s = self
                .chats
                .sessions
                .get(sid)
                .ok_or_else(|| err("chat_not_found", "no such chat"))?;
            if s.alive {
                return Ok(());
            }
            if s.meta.handoff_from.is_some() {
                return Err(err("agent_busy", "the terminal's turn is still running"));
            }
            let m = &s.meta;
            (
                m.plugin.clone(),
                m.started,
                m.vendor_session.clone(),
                m.cwd.clone(),
                m.mode.clone(),
                m.model.clone(),
                m.mcp.clone(),
                m.transcript.clone(),
                m.labels.clone(),
            )
        };
        let plugin = self.chat_plugin(&plugin_id)?;
        let c = plugin.manifest().chat.clone().expect("checked");
        // A session taken from a terminal before anyone spoke in it has nothing to resume:
        // it starts under the same id (its transcript says which).
        let resume = if resume && c.transcript == transcript::CLAUDE_JSONL && !transcript.is_empty() {
            transcript::has_conversation(&transcript)
        } else {
            resume
        };
        let mut env = self.chat_env(sid, plugin.as_ref(), self.chats.sessions[sid].own_env.as_ref());
        // Its caller's env, on top of the machine user's (plan chat-start-env). A chat that had
        // one and lost it (the runner restarted) never starts on the machine's own login instead.
        let own = {
            let s = &self.chats.sessions[sid];
            if !s.meta.env_names.is_empty() && s.own_env.is_none() {
                return Err(err(
                    "chat_env_lost",
                    "this chat was started with its own env, which is not kept once the runner restarts; \
                     start a new chat with env",
                ));
            }
            s.own_env.clone()
        };
        if let Some(o) = &own {
            overlay_own_env(&mut env, o);
        }
        let login = self.chat_login(plugin.as_ref(), &env);
        self.chat_login_allowed(plugin.as_ref(), &login)?;
        self.chat_agent_ok(plugin.as_ref())?;
        // The chat's MCP servers, looked up again at every start (a resume, a wake): one
        // the machine no longer has is refused, never left out without a word.
        let mcp_file = match &mcp {
            Some(m) if Path::new(&cwd).is_dir() => {
                let servers = mcp::resolve(m, &self.chat_claude_files(), Path::new(&cwd))?;
                if m.strict {
                    let dir = self.chats.sessions[sid].dir.clone();
                    for (k, v) in &c.mcp_strict_env {
                        env.insert(k.clone(), v.clone());
                    }
                    Some(mcp::write(&dir, servers)?)
                } else {
                    None
                }
            }
            _ => None,
        };
        let rpc = c.transport == JSON_RPC || c.transport == ACP;
        // A json-rpc agent names its session itself: there is one to reopen once it has.
        let resume = resume && (!rpc || !vendor.is_empty());
        let bin = plugin
            .manifest()
            .agent
            .binaries
            .first()
            .cloned()
            .unwrap_or_else(|| plugin.id().into());
        // The real agent binary, never the shim: PATH, login shell, install folders.
        let agent = crate::agent_path::find(&bin, self.shim_dir.as_deref())
            .map_err(|e| err("agent_not_installed", e.message(&plugin.manifest().name)))?;
        if !Path::new(&cwd).is_dir() {
            return Err(err("invalid_cwd", format!("{cwd} is not a directory")));
        }
        // Auto-approve forbidden since it was turned on (or never known): start in "Ask first".
        let mode = if mode == AUTO_APPROVE && !self.chats.auto_approve_allowed {
            if let Some(s) = self.chats.sessions.get_mut(sid) {
                s.meta.mode = "ask_first".into();
            }
            "ask_first".to_string()
        } else {
            mode
        };
        let auto = mode == AUTO_APPROVE;
        let mut doc = c
            .argv
            .iter()
            .any(|t| t == "{gen:chat-settings}")
            .then(|| self.chat_settings_doc(plugin.as_ref(), auto));
        // The add-ons of the scope a pane here would get: hooks and status line into the
        // settings, plain variables into the environment, secrets by name at launch.
        let addons = self.chat_addons(plugin.as_ref(), Path::new(&cwd), doc.as_ref(), &env);
        let mut scope = String::new();
        if let Some((hash, a)) = &addons {
            if let Some(s) = &a.settings {
                doc = Some(s.clone());
                scope = hash.clone();
            }
            for (k, v) in &a.env {
                env.insert(k.clone(), v.clone());
            }
        }
        // Resource attributes go in the process env, never the (shared) settings file.
        if let Some(v) = doc.as_mut().and_then(take_settings_resource_attrs) {
            env.insert(RESOURCE_ATTRS_ENV.into(), v);
        }
        // The caller's env wins over the add-ons' plain variables.
        if let Some(o) = &own {
            overlay_own_env(&mut env, o);
        }
        // The chat's labels win by key over whatever the child would otherwise get there
        // (its env, else what it inherits from the service).
        if let Some(l) = &labels {
            let had = env
                .get(RESOURCE_ATTRS_ENV)
                .cloned()
                .or_else(|| std::env::var(RESOURCE_ATTRS_ENV).ok())
                .unwrap_or_default();
            env.insert(RESOURCE_ATTRS_ENV.into(), merge_resource_attrs(&had, l.iter()));
        }
        let settings = match &doc {
            Some(v) => self.chat_settings(plugin.as_ref(), auto, &scope, v)?,
            None => PathBuf::new(),
        };
        let mut argv = vec![];
        for t in &c.argv {
            match t.as_str() {
                "{agent}" => argv.push(agent.to_string_lossy().into_owned()),
                "{gen:chat-settings}" => argv.push(settings.to_string_lossy().into_owned()),
                "{settings.launch.args...}" => argv.extend(self.launch.claude_args.iter().cloned()),
                other => argv.push(other.to_string()),
            }
        }
        for t in if resume { &c.resume } else { &c.new_session } {
            argv.push(t.replace("{session_id}", &vendor));
        }
        if let Some(native) = c.native_mode(&mode) {
            if !c.mode_flag.is_empty() {
                argv.push(c.mode_flag.clone());
                argv.push(native.to_string());
            }
        }
        // A model the chat picked (checked by chat_model_param when it was set).
        if !model.is_empty() && !c.model_flag.is_empty() {
            argv.push(c.model_flag.clone());
            argv.push(model);
        }
        // Strict MCP: only the generated config (checked by mcp::param when it was set).
        if let Some(f) = mcp_file {
            argv.push(c.mcp_config_flag.clone());
            argv.push(f.to_string_lossy().into_owned());
            argv.push(c.mcp_strict_flag.clone());
        }
        // The add-ons' secrets, by name: fetched by the child at launch (`secret addon-env`,
        // the same Agent binding as a pane's), never held here.
        let isolation = self.chats.sessions[sid].meta.isolation.clone();
        let mut addon_rows = addons.map(|(_, a)| (a.report, a.secret_env)).unwrap_or_default();
        let argv = if addon_rows.1.is_empty() {
            argv
        } else if !isolation.is_empty() || cfg!(windows) {
            let why = if cfg!(windows) {
                "on Windows"
            } else {
                "in an isolated chat"
            };
            for r in addon_rows.0.iter_mut().filter(|r| r["status"] == "built") {
                r["chat"] = json!(format!("Its secrets are not given to a chat {why} yet"));
            }
            argv
        } else {
            let dir = self.chats.sessions[sid].dir.clone();
            let file = dir.join(crate::addon_gen::ADDON_ENV);
            let body = crate::addon_gen::addon_env_doc(plugin.id(), &addon_rows.1);
            crate::config::write_private(&file, body.as_bytes()).map_err(|e| err("internal", e))?;
            crate::addon_gen::chat_secret_wrap(&self.opts.hook_exe, &file, argv)
        };
        if let Some(s) = self.chats.sessions.get_mut(sid) {
            s.addons = addon_rows.0;
        }
        // Literal secrets the child can see are masked in every event.
        // An isolated agent (a task's) starts inside its wrapper, with the variables set
        // for it (and its login's) named to the template's `{secret}` word.
        let argv = if isolation.is_empty() {
            argv
        } else {
            let mut names: Vec<String> = env.keys().cloned().collect();
            for n in c.login_env.values().flatten() {
                if env.contains_key(n) || std::env::var_os(n).is_some() {
                    names.push(n.clone());
                }
            }
            names.retain(|n| crate::launch_config::valid_env_name(n));
            names.sort();
            names.dedup();
            self.opts.isolation.wrap(&isolation, Path::new(&cwd), &names, argv)?
        };
        let mut masker = Masker::from_env(
            std::env::vars()
                .collect::<Vec<_>>()
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str())),
        );
        for (k, v) in &env {
            if mask::is_secret_name(k) {
                masker.add(v);
            }
        }
        // Every value of its own env is a secret, whatever its name.
        for (_, v) in own.iter().flat_map(|o| o.iter()) {
            masker.add(v);
        }
        masker.machine = self.secrets.shared();
        let (hid, stderr) = {
            let s = self.chats.sessions.get_mut(sid).expect("checked");
            s.meta.incarnation += 1;
            s.meta.offset = 0;
            s.meta.login = login.clone();
            s.meta.engine = if rpc { c.transport.clone() } else { String::new() };
            s.recv_end = 0;
            s.buf.clear();
            s.resync = false;
            s.masker = masker;
            (s.hid(), s.dir.join("stderr.log"))
        };
        let spec = tmuxedo_holder::wire::SpawnSpec {
            id: hid.clone(),
            argv,
            cwd: Some(cwd.clone()),
            env,
            // The holder scrubs CLAUDE_CODE_* from what a child inherits; the caller's own
            // names (CLAUDE_CODE_OAUTH_TOKEN) are kept (chat_env_supported checked it can),
            // and so is the runner's telemetry env.
            keep_env: self.chat_keep_env(plugin.as_ref(), own.as_ref()),
            cols: 80,
            rows: 24,
        };
        let call = self
            .holder
            .spawn_pipe(spec, Some(stderr.to_string_lossy().into_owned()));
        let got = tokio::time::timeout(Duration::from_secs(5), call).await;
        let pid = match got {
            Ok(Ok(v)) if v["pipe"] == true => v["pid"].as_u64().unwrap_or(0) as u32,
            Ok(Ok(_)) => {
                // An older holder ran it in a terminal: stop it.
                self.holder.kill_nowait(&hid, crate::platform::sig::SIGKILL);
                return Err(err(
                    "holder_outdated",
                    "this machine's holder is too old for chat; restart the tmuxedo service (or the machine) to update it",
                ));
            }
            Ok(Err(e)) => return Err(err("spawn_failed", format!("could not start {}: {e}", plugin.manifest().name))),
            Err(_) => {
                return Err(err(
                    "holder_outdated",
                    "this machine's holder did not answer a chat start; restart the tmuxedo service (or the machine) to update it",
                ))
            }
        };
        self.holder.attach_nowait(&hid, 0);
        if rpc {
            // The handshake: hello, then the conversation (new, or the one this chat already has).
            let native = c.native_mode(&mode).map(str::to_owned);
            let s = self.chats.sessions.get_mut(sid).expect("checked");
            let hello = rpc_eng!(
                s.meta,
                begin(
                    resume.then_some(vendor.as_str()),
                    &cwd,
                    native.as_deref(),
                    env!("CARGO_PKG_VERSION"),
                )
            );
            s.rpc_deadline = Some((Instant::now() + RPC_HANDSHAKE, "start"));
            self.holder.input(&hid, &hello);
        }
        crate::log!(
            "chat {sid}: started {} ({}){}",
            plugin.id(),
            hid,
            if resume { " resuming" } else { "" }
        );
        let features = c.features.clone();
        let model = {
            let s = self.chats.sessions.get_mut(sid).expect("checked");
            s.alive = true;
            s.pid = pid;
            s.idle_since = Instant::now();
            s.meta.tr.msg = None;
            s.meta.tr.tools.clear();
            s.meta.tr.interrupting = false;
            // What the CLI last reported, else the model this chat asked for.
            s.meta
                .tr
                .model
                .clone()
                .or_else(|| Some(s.meta.model.clone()).filter(|m| !m.is_empty()))
        };
        self.chat_emit(
            sid,
            ChatBody::SessionOpened {
                plugin: plugin.id().into(),
                cwd,
                mode,
                login,
                model,
                mcp,
                features,
                resumed_from: resume.then_some(vendor),
            },
            None,
            0,
        )
        .await;
        Ok(())
    }

    /// Number, mask, log and relay one event.
    pub(crate) async fn chat_emit(&mut self, sid: &str, body: ChatBody, agent_path: Option<String>, src: u64) {
        // An agent tool refused a macOS privacy-protected folder (crate::privacy).
        if let ChatBody::ToolDone {
            status,
            output,
            summary,
            ..
        } = &body
        {
            if status == "failed" && cfg!(target_os = "macos") {
                let lines: Vec<String> = [output, summary]
                    .into_iter()
                    .flatten()
                    .flat_map(|t| t.lines())
                    .filter(|l| l.to_lowercase().contains("operation not permitted"))
                    .take(8)
                    .map(str::to_string)
                    .collect();
                if let Some(cwd) = self.chats.sessions.get(sid).map(|s| s.meta.cwd.clone()) {
                    self.privacy_seen(&format!("chat:{sid}"), Path::new(&cwd), lines).await;
                }
            }
        }
        let Some(s) = self.chats.sessions.get_mut(sid) else {
            return;
        };
        let kind = body.kind();
        let ephemeral = body.ephemeral();
        let seq = if ephemeral { 0 } else { s.log.last_seq + 1 };
        let ev = ChatEvent {
            seq,
            at: iso_now(),
            session_id: sid.to_string(),
            turn_id: s.meta.turn.clone(),
            agent_path,
            body,
        };
        let Ok(mut v) = serde_json::to_value(&ev) else { return };
        // What a tool took and gave back, a thought, an error and the CLI's stray output are
        // text chosen by programs: no terminal control sequence survives, and they go BEFORE
        // masking, so a secret split by one is masked whole (docs/design/chat-tools.md §15).
        if matches!(
            kind,
            "tool.started" | "tool.updated" | "tool.done" | "tool.progress" | "thought.done" | "turn.done" | "notice"
        ) {
            mask::strip_value(&mut v);
        }
        s.masker.value(&mut v);
        fit(&mut v);
        // Add-ons that asked for this status event get it as the log keeps it.
        if !self.addon_events.is_empty() && tmuxedo_protocol::addon::STATUS_EVENTS.contains(&kind) {
            self.addon_events
                .offer(kind, &s.meta.plugin, &s.meta.vendor_session, &v);
        }
        if !ephemeral {
            if let Err(e) = s.log.append(&v, src) {
                crate::log!("chat {sid}: writing the log: {e}");
            }
            s.meta.last_at = ev.at.clone();
            if matches!(kind, "message.done" | "message.user") {
                s.meta.preview = preview(v["text"].as_str().unwrap_or(""), 140);
                s.meta.preview_by = preview_by(kind).into();
                if kind == "message.done" {
                    s.last_reply = claude::cut(v["text"].as_str().unwrap_or(""), crate::task::RESULT_MAX);
                    s.last_reply_turn = ev.turn_id.clone();
                }
            }
            if kind == "files.changed" {
                let root = Path::new(&s.meta.cwd);
                for f in v["files"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                    let p = f["path"].as_str().unwrap_or("");
                    if let Ok(rel) = files::relative(root, p) {
                        s.turn_files.insert(rel.to_string_lossy().into_owned());
                    }
                }
            }
        }
        // Search history (crate::history): the owner's words and the agent's replies, for a
        // project that keeps it. The store masks again before the write.
        let hist = (!ephemeral && matches!(kind, "message.done" | "message.user") && self.history.is_on()).then(|| {
            (
                s.meta.cwd.clone(),
                crate::history::Entry {
                    at_ms: crate::util::now_ms() as i64,
                    kind: "chat",
                    session: sid.to_string(),
                    title: s.meta.title.clone(),
                    agent: s.meta.plugin.clone(),
                    turn: s.meta.turn.clone(),
                    line: None,
                    text: v["text"].as_str().unwrap_or("").to_string(),
                },
                s.masker.clone(),
            )
        });
        let frame = ChatFrame {
            gap: false,
            ephemeral,
            req: 0,
            session_id: sid.to_string(),
            seq: if ephemeral { s.log.last_seq } else { seq },
            payload: serde_json::to_vec(&v).unwrap_or_default(),
        };
        let attached = s.attached;
        if attached {
            if let Ok(b) = frame.encode() {
                self.queue_msg(Message::Binary(b.into()));
            }
        }
        if let Some((cwd, entry, masker)) = hist {
            self.history_chat(&cwd, entry, masker);
        }
        // Login health (claude_auth): a chat's words about its login count like a pane's screen,
        // and a turn that completes proves the login works.
        if self.chats.sessions[sid].meta.plugin == crate::plugin::DEFAULT_PLUGIN && self.auth.is_some() {
            let text = match kind {
                "turn.done" if v["status"] == "failed" => v["error"].as_str(),
                // What the CLI printed outside its protocol, and its last words on exit (not the
                // conversation: a reply quoting such a message is not a login problem).
                "notice" if matches!(v["code"].as_str(), Some("agent_output" | "agent_exited")) => v["text"].as_str(),
                _ => None,
            };
            let c = match text.and_then(crate::claude_auth::screen_rule) {
                Some(rule) => {
                    let state = crate::claude_auth::screen_state(rule);
                    self.auth.as_mut().and_then(|a| a.text_hit("", rule, state, "chat"))
                }
                None if kind == "turn.done" && v["status"] == "completed" => {
                    self.auth.as_mut().and_then(|a| a.turn_completed(""))
                }
                None => None,
            };
            self.auth_changed(c).await;
        }
        // Agent status events also go to the machine event log (mirror.rs), so a client
        // follows them with `GET /machines/{id}/events?type=agent.limits` and no chat open.
        let agent = self.chats.sessions[sid].meta.plugin.clone();
        if let Some(data) = self
            .chats
            .sessions
            .get_mut(sid)
            .and_then(|s| s.mirror.pick(kind, &v, &agent, Instant::now()))
        {
            self.send_event("", kind, data).await;
        }
        // The machine's needs-you set carries every chat's open items (crate::needs).
        if kind == "needs.opened" || kind == "needs.resolved" {
            self.needs_sync(crate::needs::MACHINE).await;
        }
        // Push for a needs-you item (web: `chat_needs`, same notification group as a blocked agent).
        if kind == "needs.opened" {
            let it = &v["item"];
            let data = json!({
                "sessionId": sid, "needId": it["id"], "kind": it["kind"], "risk": it["risk"],
                "title": it["title"], "tool": it["tool"], "agent": self.chats.sessions[sid].meta.plugin,
            });
            self.send_event("", "chat_needs", data).await;
        }
    }

    /// The calls still open are `cancelled`: their turn is about to end as
    /// interrupted without the agent's own word (it exited, or the machine restarted).
    async fn chat_cancel_open(&mut self, sid: &str) {
        let Some(s) = self.chats.sessions.get_mut(sid) else {
            return;
        };
        let open = if s.rpc() {
            rpc_eng!(s.meta, cancel_open())
        } else {
            s.meta.tr.cancel_open()
        };
        for e in open {
            self.chat_emit(sid, e.body, e.agent_path, 0).await;
        }
    }

    async fn chat_notice(&mut self, sid: &str, code: &str, text: String) {
        self.chat_emit(
            sid,
            ChatBody::Notice {
                code: code.into(),
                text,
                native: None,
            },
            None,
            0,
        )
        .await;
    }

    fn chat_save(&mut self, sid: &str) {
        if let Some(s) = self.chats.sessions.get_mut(sid) {
            s.save();
        }
    }

    // ── holder events ────────────────────────────────────────────────────

    fn chat_by_hid(&self, hid: &str) -> Option<String> {
        let rest = hid.strip_prefix("chat-")?;
        let (id, n) = rest.rsplit_once('-')?;
        let s = self.chats.sessions.get(id)?;
        (n.parse::<u32>().ok() == Some(s.meta.incarnation)).then(|| id.to_string())
    }

    /// Whether a holder id is a chat child's (handled here, never a pane).
    pub(crate) fn chat_owns(&self, hid: &str) -> bool {
        hid.starts_with("chat-")
    }

    pub(crate) async fn chat_attached_holder(&mut self, hid: &str, from: u64, gap: bool) {
        let Some(sid) = self.chat_by_hid(hid) else { return };
        let s = self.chats.sessions.get_mut(&sid).expect("by hid");
        s.recv_end = from;
        s.buf.clear();
        if gap {
            s.resync = true;
            self.chat_notice(
                &sid,
                "output_lost",
                "Some of the agent's output was lost while the runner was away.".into(),
            )
            .await;
        }
    }

    pub(crate) async fn chat_data(&mut self, hid: &str, offset: u64, bytes: &[u8]) {
        let Some(sid) = self.chat_by_hid(hid) else { return };
        let mut lines: Vec<(Vec<u8>, u64)> = vec![];
        let mut lost = false;
        {
            let s = self.chats.sessions.get_mut(&sid).expect("by hid");
            if offset > s.recv_end {
                // The holder's ring wrapped past what we had.
                s.buf.clear();
                s.resync = true;
                s.recv_end = offset;
                lost = true;
            }
            let skip = (s.recv_end - offset) as usize;
            if skip >= bytes.len() {
                return;
            }
            let data = &bytes[skip..];
            let max = if s.rpc() { codex::MAX_FRAME } else { MAX_LINE };
            let mut pos = s.recv_end - s.buf.len() as u64;
            let old = s.buf.len();
            s.buf.extend_from_slice(data);
            s.recv_end += data.len() as u64;
            for line in take_lines(&mut s.buf, old) {
                pos += line.len() as u64;
                if std::mem::take(&mut s.resync) {
                    s.meta.offset = pos;
                    continue;
                }
                if line.len() > max {
                    s.meta.offset = pos;
                    lost = true;
                    continue;
                }
                lines.push((line, pos));
            }
            if s.resync {
                // Still inside a line that is being dropped: nothing of it is kept (or reported twice).
                s.buf.clear();
            }
            if s.buf.len() > max {
                s.buf.clear();
                s.resync = true;
                lost = true;
            }
        }
        if lost {
            self.chat_notice(
                &sid,
                "output_lost",
                "Some of the agent's output was too large or lost and is not shown.".into(),
            )
            .await;
        }
        for (line, end) in lines {
            self.chat_line(&sid, &line, end).await;
        }
        self.chat_save(&sid);
    }

    async fn chat_line(&mut self, sid: &str, line: &[u8], end: u64) {
        let text = String::from_utf8_lossy(line);
        let text = text.trim();
        let mut side = None;
        let (emits, src) = {
            let s = self.chats.sessions.get_mut(sid).expect("checked");
            s.meta.offset = end;
            if text.is_empty() {
                return;
            }
            let src = s.src(end);
            s.meta.tr.now_ms = crate::util::now_ms();
            let cwd = s.meta.cwd.clone();
            let exists = move |p: &str| {
                let p = Path::new(p);
                if p.is_absolute() {
                    p.exists()
                } else {
                    Path::new(&cwd).join(p).exists()
                }
            };
            let rpc = s.rpc();
            let emits = match serde_json::from_str::<Value>(text) {
                Ok(v) if v.is_object() && rpc => {
                    rpc_eng!(s.meta, now_ms = crate::util::now_ms());
                    let o = rpc_eng!(s.meta, line(&v));
                    side = Some((o.writes, o.asks, o.thread, o.fatal));
                    o.emits
                }
                Ok(v) if v.is_object() => s.meta.tr.line(&v, &exists),
                _ => {
                    // Not JSON: the CLI printed something else on stdout.
                    vec![claude::Emit {
                        body: ChatBody::Notice {
                            code: "agent_output".into(),
                            text: claude::cut(text, 2000),
                            native: None,
                        },
                        agent_path: None,
                    }]
                }
            };
            (emits, src)
        };
        // A runner that restarted handles the last lines again: what is in the log is not sent twice.
        let mut skip = self.chats.sessions[sid].log.already_logged(src);
        if let Some((writes, asks, thread, fatal)) = side {
            self.chat_rpc_side(sid, writes, asks, thread, fatal).await;
        }
        for e in emits {
            let done = matches!(e.body, ChatBody::TurnDone { .. });
            if skip > 0 {
                if !e.body.ephemeral() {
                    skip -= 1;
                }
                if done {
                    if let Some(s) = self.chats.sessions.get_mut(sid) {
                        s.meta.turn = None;
                    }
                }
                continue;
            }
            if done {
                self.chat_rpc_turn_over(sid).await;
            }
            self.chat_emit(sid, e.body, e.agent_path, src).await;
            if done {
                self.chat_turn_ended(sid).await;
            }
        }
    }

    /// What a json-rpc line asks of the host besides its events: lines for the child, decisions
    /// to open (needs-you items answered by the request's id, never a hook), the session's
    /// name, or a handshake that failed.
    async fn chat_rpc_side(
        &mut self,
        sid: &str,
        writes: Vec<Vec<u8>>,
        asks: Vec<codex::Ask>,
        thread: Option<String>,
        fatal: Option<String>,
    ) {
        let Some(s) = self.chats.sessions.get_mut(sid) else {
            return;
        };
        let hid = s.hid();
        let cwd = s.meta.cwd.clone();
        let mut bound = false;
        if let Some(t) = thread {
            s.rpc_deadline = None;
            bound = s.meta.vendor_session != t;
            s.meta.vendor_session = t;
        }
        for w in &writes {
            self.holder.input(&hid, w);
        }
        for ask in asks {
            let id = crate::util::random_id();
            let deadline = Instant::now() + HOLD.min(self.opts.prompt_hold);
            let expires =
                crate::util::iso(crate::util::now_ms() + deadline.duration_since(Instant::now()).as_millis() as u64);
            let s = self.chats.sessions.get_mut(sid).expect("checked");
            if s.needs.len() >= 64 {
                // More open questions than a person can answer: the rest are refused.
                let no = if s.meta.engine == ACP {
                    acp::refuse(&ask)
                } else {
                    codex::answer(&ask.rpc, "decline")
                };
                self.holder.input(&hid, &no);
                continue;
            }
            let item = rpc_eng!(s.meta, needs_item(&ask, &id, &expires, &cwd));
            rpc_eng!(s.meta, opened(&ask));
            s.needs.insert(
                id.clone(),
                OpenNeed {
                    item: item.clone(),
                    native: json!({ "rpc": ask.rpc }),
                    reply: None,
                    deadline,
                },
            );
            crate::log!(
                "chat {sid}: needs you ({} {}, {})",
                item.kind,
                item.tool.as_deref().unwrap_or(""),
                item.risk
            );
            self.chat_save(sid);
            self.chat_emit(sid, ChatBody::NeedsOpened { item }, None, 0).await;
        }
        if let Some(why) = fatal {
            crate::log!("chat {sid}: the agent refused the handshake; stopping it");
            self.chat_notice(sid, "agent_failed", why).await;
            self.holder.kill_nowait(&hid, crate::platform::sig::SIGTERM);
        }
        if bound {
            self.chat_offers_changed().await;
        }
    }

    /// Answer one approval a json-rpc agent asked for (`rpc`: its request id).
    fn chat_rpc_answer(&mut self, sid: &str, rpc: &Value, decision: &str) {
        let Some(s) = self.chats.sessions.get_mut(sid).filter(|s| s.rpc() && s.alive) else {
            return;
        };
        let hid = s.hid();
        for w in rpc_eng!(s.meta, answer_one(rpc, decision)) {
            self.holder.input(&hid, &w);
        }
    }

    /// Answer one request an ACP agent made with the person's whole answer (a question's picks).
    fn chat_rpc_answer_with(&mut self, sid: &str, rpc: &Value, decision: &str, r: &claude::Response) {
        let Some(s) = self.chats.sessions.get_mut(sid).filter(|s| s.rpc() && s.alive) else {
            return;
        };
        let hid = s.hid();
        for w in s.meta.acp.answer_with(rpc, decision, Some(r)) {
            self.holder.input(&hid, &w);
        }
    }

    /// A json-rpc agent ended its turn: what it still asked is withdrawn (it will not read an answer).
    async fn chat_rpc_turn_over(&mut self, sid: &str) {
        let Some(s) = self.chats.sessions.get_mut(sid).filter(|s| s.rpc()) else {
            return;
        };
        s.rpc_deadline = None;
        let open: Vec<String> = std::mem::take(&mut s.needs).into_keys().collect();
        for id in open {
            self.chat_emit(
                sid,
                ChatBody::NeedsResolved {
                    id,
                    outcome: "cancelled".into(),
                    by: None,
                    response: Value::Null,
                },
                None,
                0,
            )
            .await;
        }
    }

    /// After `turn.done`: the next queued message, a mode change, or idle.
    async fn chat_turn_ended(&mut self, sid: &str) {
        self.chat_flush_auto(sid).await;
        self.chat_scan_changes(sid).await;
        let (next, park) = {
            let s = self.chats.sessions.get_mut(sid).expect("checked");
            s.meta.turn = None;
            s.idle_since = Instant::now();
            s.meta.started = true;
            let park = std::mem::take(&mut s.mode_after_turn) | std::mem::take(&mut s.model_after_turn);
            (if park { None } else { s.queue.pop_front() }, park)
        };
        if park {
            self.chat_stop(sid, Stop::Park);
        } else if let Some(text) = next {
            self.chat_deliver(sid, &text).await;
        }
        self.chat_save(sid);
    }

    pub(crate) async fn chat_exit(&mut self, hid: &str, code: Option<i32>, signal: Option<String>) {
        let holder = self.holder.clone();
        let h = hid.to_string();
        tokio::spawn(async move {
            let _ = holder.remove(&h).await;
        });
        let Some(sid) = self.chat_by_hid(hid) else { return };
        let (stopping, turn_open, interrupting, needs, stderr) = {
            let s = self.chats.sessions.get_mut(&sid).expect("by hid");
            s.alive = false;
            let needs: Vec<(String, Option<ReplyTo>)> = std::mem::take(&mut s.needs)
                .into_iter()
                .map(|(k, n)| (k, n.reply))
                .collect();
            let stderr = std::fs::read(s.dir.join("stderr.log")).ok().and_then(|b| {
                let t = String::from_utf8_lossy(&b[b.len().saturating_sub(2048)..]).into_owned();
                t.lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .map(|l| claude::cut(l.trim(), 300))
            });
            (
                s.stopping.take(),
                s.meta.turn.is_some(),
                s.meta.tr.interrupting || s.meta.cx.interrupting || s.meta.acp.interrupting,
                needs,
                stderr,
            )
        };
        crate::log!("chat {sid}: agent exited (code {code:?}, signal {signal:?})");
        self.chat_flush_auto(&sid).await;
        for (id, reply) in needs {
            if let Some(r) = reply {
                respond(r, Ok(json!({})), self);
            }
            self.chat_emit(
                &sid,
                ChatBody::NeedsResolved {
                    id,
                    outcome: "cancelled".into(),
                    by: None,
                    response: Value::Null,
                },
                None,
                0,
            )
            .await;
        }
        let clean = code == Some(0) && signal.is_none();
        let why = || match &stderr {
            Some(l) => format!("The agent stopped: {l}"),
            None => format!(
                "The agent stopped ({}).",
                signal
                    .clone()
                    .unwrap_or_else(|| format!("exit code {}", code.unwrap_or(-1)))
            ),
        };
        if turn_open {
            let interrupted = interrupting || stopping.is_some();
            if interrupted {
                self.chat_cancel_open(&sid).await;
            }
            self.chat_emit(
                &sid,
                ChatBody::TurnDone {
                    status: if interrupted { "interrupted" } else { "failed" }.into(),
                    error: (!interrupted).then(why),
                    usage: None,
                },
                None,
                0,
            )
            .await;
        }
        {
            let s = self.chats.sessions.get_mut(&sid).expect("by hid");
            s.meta.turn = None;
            s.meta.tr.interrupting = false;
            s.meta.tr.tools.clear();
            s.meta.tr.edits.clear();
            // The app-server went, and with it its thread handle, its requests and what it asked.
            let model = s.meta.cx.model.take();
            s.meta.cx = codex::CState {
                model,
                ..Default::default()
            };
            s.meta.acp.reset();
            s.rpc_deadline = None;
        }
        match stopping {
            Some(Stop::Close) => {
                self.chat_emit(
                    &sid,
                    ChatBody::SessionClosed {
                        reason: "closed".into(),
                    },
                    None,
                    0,
                )
                .await;
                if let Some(s) = self.chats.sessions.get_mut(&sid) {
                    s.meta.status = "closed".into();
                }
                self.chat_env_forget(&sid);
            }
            Some(Stop::Handoff) => {
                let r = self.chat_to_terminal(&sid).await;
                let reply = self.chats.sessions.get_mut(&sid).and_then(|s| s.pending.take());
                if let Some(reply) = reply {
                    respond(reply, r, self);
                }
            }
            Some(Stop::Park) => {}
            None if !clean && !interrupting => {
                let t = format!("{} Send a message to continue.", why());
                self.chat_notice(&sid, "agent_exited", t).await;
            }
            None => {}
        }
        // A queued message still goes out (the agent resumes for it).
        let next = self
            .chats
            .sessions
            .get_mut(&sid)
            .filter(|s| !matches!(s.meta.status.as_str(), "closed" | "terminal"))
            .and_then(|s| s.queue.pop_front());
        if let Some(text) = next {
            match self.chat_spawn(&sid).await {
                Ok(()) => self.chat_deliver(&sid, &text).await,
                Err(e) => self.chat_notice(&sid, &e.code, e.message).await,
            }
        }
        self.chat_save(&sid);
    }

    /// Ask the child to stop (SIGTERM to its group); what follows is decided at its exit.
    fn chat_stop(&mut self, sid: &str, why: Stop) {
        let Some(s) = self.chats.sessions.get_mut(sid) else {
            return;
        };
        if !s.alive {
            return;
        }
        s.stopping = Some(why);
        let hid = s.hid();
        self.holder.kill_nowait(&hid, crate::platform::sig::SIGTERM);
    }

    // ── gateway ──────────────────────────────────────────────────────────

    /// `chat_attach {req, sessionId, from}`: replay, `chat_attached`, then live.
    pub(crate) fn chat_attach(&mut self, req: u32, sid: &str, from: Option<u64>) {
        let Some(s) = self.chats.sessions.get_mut(sid) else {
            let f = RunnerFrame::ChatAttached {
                req,
                session_id: sid.into(),
                ok: false,
                last_seq: 0,
                code: Some("chat_not_found".into()),
            };
            self.queue_msg(Message::Text(f.to_json().into()));
            return;
        };
        s.attached = true;
        s.unwatched_since = None;
        s.idle_since = Instant::now();
        let from = from.unwrap_or(1).max(1);
        let gap = s.log.first_seq > 0 && from < s.log.first_seq;
        let events = s.log.read(from, usize::MAX);
        let last_seq = s.log.last_seq;
        let mut out = vec![];
        for (i, ev) in events.iter().enumerate() {
            let f = ChatFrame {
                gap: gap && i == 0,
                ephemeral: false,
                req,
                session_id: sid.into(),
                seq: ev["seq"].as_u64().unwrap_or(0),
                payload: serde_json::to_vec(ev).unwrap_or_default(),
            };
            if let Ok(b) = f.encode() {
                out.push(Message::Binary(b.into()));
            }
        }
        for m in out {
            self.queue_msg(m);
        }
        let f = RunnerFrame::ChatAttached {
            req,
            session_id: sid.into(),
            ok: true,
            last_seq,
            code: None,
        };
        self.queue_msg(Message::Text(f.to_json().into()));
    }

    pub(crate) fn chat_detach(&mut self, sid: &str) {
        if let Some(s) = self.chats.sessions.get_mut(sid) {
            s.attached = false;
            s.idle_since = Instant::now();
            s.unwatched_since = Some(Instant::now());
        }
    }

    /// The gateway connection went away: nobody watches until it re-attaches.
    pub(crate) fn chat_gateway_reset(&mut self) {
        for s in self.chats.sessions.values_mut() {
            s.attached = false;
            s.unwatched_since.get_or_insert_with(Instant::now);
        }
    }

    // ── hooks ────────────────────────────────────────────────────────────

    /// A hook from a chat child (`chatId`): a hold becomes a needs-you item;
    /// anything else is answered at once (the stream carries the rest).
    pub(crate) async fn chat_hook(&mut self, req: LocalReq) {
        let sid = req.params["chatId"].as_str().unwrap_or("").to_string();
        let native = req.params["event"].clone();
        let guard = req.params["guard"] == true;
        let reply = ReplyTo::Local(req.reply);
        log_hook_shape(&native, guard);
        if guard {
            let r = self.chat_guard(&sid, &native).await;
            respond(reply, Ok(r), self);
            return;
        }
        let Some((plugin_id, cwd)) = self.chats.sessions.get_mut(&sid).filter(|s| s.alive).map(|s| {
            s.hooks_seen += 1;
            (s.meta.plugin.clone(), s.meta.cwd.clone())
        }) else {
            respond(reply, Ok(json!({})), self);
            return;
        };
        let plugin = match self.chat_plugin(&plugin_id) {
            Ok(p) => p,
            Err(_) => {
                respond(reply, Ok(json!({})), self);
                return;
            }
        };
        let holds = plugin
            .manifest()
            .chat
            .as_ref()
            .map(|c| c.holds.clone())
            .unwrap_or_default();
        let event = native["hook_event_name"].as_str().unwrap_or("");
        let tool = native["tool_name"].as_str().unwrap_or("");
        let held = holds
            .iter()
            .any(|h| h.event == event && (h.tool.is_empty() || h.tool == tool));
        let id = crate::util::random_id();
        let deadline = Instant::now() + HOLD.min(self.opts.prompt_hold);
        let expires =
            crate::util::iso(crate::util::now_ms() + deadline.duration_since(Instant::now()).as_millis() as u64);
        let item = if held {
            claude::needs_item(&native, &id, &expires, &cwd)
        } else {
            None
        };
        let Some(item) = item else {
            respond(reply, Ok(json!({})), self);
            return;
        };
        {
            let s = self.chats.sessions.get_mut(&sid).expect("checked");
            s.needs.insert(
                id.clone(),
                OpenNeed {
                    item: item.clone(),
                    native,
                    reply: Some(reply),
                    deadline,
                },
            );
        }
        crate::log!(
            "chat {sid}: needs you ({} {}, {})",
            item.kind,
            item.tool.as_deref().unwrap_or(""),
            item.risk
        );
        // On disk before anyone hears of it: a runner that dies now closes it at its restart.
        self.chat_save(&sid);
        self.chat_emit(&sid, ChatBody::NeedsOpened { item }, None, 0).await;
    }

    /// Auto-approve's guard (design §11 "Bypass permissions"): the CLI runs in
    /// its bypass mode and asks this, through `hook --guard`, before every
    /// tool. The high-risk classes (git push, package installs, `sudo`,
    /// deletes and edits outside the project, network use, credential reads)
    /// are the **never** list: blocked here whatever the mode, with the
    /// reason told to the agent and shown in the chat. Everything else goes
    /// on; it is logged in the chat (its tool rows) and audited as a
    /// `chat_auto` machine event (one per turn for what was approved, one per
    /// block). The hook fails closed when this cannot answer.
    async fn chat_guard(&mut self, sid: &str, native: &Value) -> Value {
        let deny = |why: String| {
            json!({ "output": { "hookSpecificOutput": {
                "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": why,
            }}})
        };
        let tool = native["tool_name"].as_str().unwrap_or("").to_string();
        let input = native.get("tool_input").cloned().unwrap_or(Value::Null);
        let Some(s) = self.chats.sessions.get_mut(sid).filter(|s| s.alive) else {
            return deny("tmuxedo blocked this: the chat it belongs to is not running.".into());
        };
        s.hooks_seen += 1;
        // A question is held by its own hook: a person answers it.
        if tool == "AskUserQuestion" {
            return json!({ "allow": true });
        }
        let (cwd, plugin) = (s.meta.cwd.clone(), s.meta.plugin.clone());
        if s.meta.mode != AUTO_APPROVE || !self.chats.auto_approve_allowed {
            // Switched off mid-turn: the CLI is still in bypass until the turn ends; nothing goes unasked.
            s.meta.tr.deny(native);
            return deny(
                "tmuxedo blocked this: Auto-approve was turned off for this chat. Tell the user what you wanted to do; \
                 the next message runs in Ask first."
                    .into(),
            );
        }
        let (_, title) = claude::tool_kind_title(&tool, &input);
        let title = s.masker.text(&claude::cut(&title, 200));
        match claude::risk(&tool, &input, &cwd) {
            Some(why) => {
                crate::log!("chat {sid}: Auto-approve blocked {tool} ({why})");
                let text = format!(
                    "Auto-approve never allows this ({}): {title} was blocked. Turn Auto-approve off to approve it yourself.",
                    why.to_lowercase()
                );
                s.meta.tr.deny(native);
                self.chat_notice(sid, "auto_blocked", text).await;
                let data = json!({
                    "sessionId": sid, "action": "blocked", "tool": tool, "title": title, "why": why, "agent": plugin,
                });
                self.send_event("", "chat_auto", data).await;
                self.chat_save(sid);
                deny(format!(
                    "tmuxedo blocked this: Auto-approve never allows actions that are high risk ({}). \
                     Ask the user to turn Auto-approve off and approve it themselves.",
                    why.to_lowercase()
                ))
            }
            None => {
                let s = self.chats.sessions.get_mut(sid).expect("checked");
                s.auto_approved.push(format!("{tool}: {title}"));
                json!({ "allow": true })
            }
        }
    }

    /// The audit row for what Auto-approve let through in a turn (one machine event).
    async fn chat_flush_auto(&mut self, sid: &str) {
        let Some(s) = self.chats.sessions.get_mut(sid) else {
            return;
        };
        if s.auto_approved.is_empty() {
            return;
        }
        let list = std::mem::take(&mut s.auto_approved);
        let n = list.len();
        let data = json!({
            "sessionId": sid, "action": "approved", "count": n,
            "tools": list.into_iter().take(50).collect::<Vec<_>>(), "agent": s.meta.plugin,
        });
        self.send_event("", "chat_auto", data).await;
    }

    /// The turn-end scan (design §7.1's "watch", done cheaply): files git sees
    /// as new or changed since the turn started that no tool event named (a
    /// shell command's output, a build report) become `files.changed` with
    /// `source: watch`. Git's own ignore rules apply; a folder that is not a
    /// repository is not scanned.
    async fn chat_scan_changes(&mut self, sid: &str) {
        let Some(s) = self.chats.sessions.get_mut(sid) else {
            return;
        };
        let Some(before) = s.scan_base.take() else { return };
        let said = std::mem::take(&mut s.turn_files);
        let cwd = s.meta.cwd.clone();
        let Some(after) = files::git_snapshot(Path::new(&cwd)).await else {
            return;
        };
        let changes = files::snapshot_changes(&before, &after, &said);
        if changes.is_empty() {
            return;
        }
        let root = Path::new(&cwd);
        let list = changes
            .into_iter()
            .take(200)
            .map(|(rel, change)| tmuxedo_protocol::chat::FileChange {
                path: root.join(rel).to_string_lossy().into_owned(),
                change: change.into(),
                source: "watch".into(),
                tool_id: None,
            })
            .collect();
        self.chat_emit(sid, ChatBody::FilesChanged { files: list }, None, 0)
            .await;
    }

    /// `chat.file {session_id, path}`: one file of the chat's work folder for
    /// the Files panel (Preview · Raw · Changes), confined, secrets refused,
    /// masked (see [`files`]). `changes`: `{kind: new}` for a file this chat
    /// created, `{kind: tool, diffs}` from its edit tools, `{kind: git,
    /// patch}` for another change to a tracked file, else `{kind: none}`.
    async fn chat_file(&mut self, p: &Value) -> ApiResult {
        let path = str_param(p, "path")
            .ok_or_else(|| err("invalid_params", "path is required"))?
            .to_string();
        let (cwd, history) = {
            let s = self.chat_mut(p)?;
            (s.meta.cwd.clone(), s.log.read(1, usize::MAX))
        };
        let root = PathBuf::from(&cwd);
        let refused = |r: files::Refusal| {
            let (code, msg) = r.code();
            err(code, msg)
        };
        let rel = files::relative(&root, &path).map_err(refused)?;
        let rel_s = rel.to_string_lossy().into_owned();
        // The jail walks from the folder's open handle and follows no link (docs/design/file-browser.md §3.4).
        let opened = crate::jail::Root::open_trusted(&root)
            .and_then(|r| r.open_file(&rel_s, Default::default()))
            .map_err(|r| refused(r.into()))?;
        let (f, real) = (opened.file, opened.real);
        let name = rel
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut c = files::read_content(f, &name).map_err(|e| err("file_unreadable", e.to_string()))?;
        // What this chat did to it, from its own (masked) log.
        let same = |v: &Value| files::relative(&root, v.as_str().unwrap_or("")).is_ok_and(|r| r == rel);
        let created = history.iter().any(|e| {
            e["type"] == "files.changed"
                && e["files"]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|f| f["change"] == "created" && same(&f["path"])))
        });
        let diffs: Vec<Value> = history
            .iter()
            .filter(|e| e["type"] == "tool.updated" && same(&e["diff"]["path"]))
            .map(|e| json!({ "oldText": e["diff"]["oldText"], "newText": e["diff"]["newText"] }))
            .collect();
        let patch = if created || !diffs.is_empty() {
            None
        } else {
            files::git_patch(&root, &rel).await
        };
        let s = self.chat_mut(p)?;
        let changes = if created {
            json!({ "kind": "new" })
        } else if !diffs.is_empty() {
            json!({ "kind": "tool", "diffs": diffs })
        } else if let Some(patch) = patch {
            json!({ "kind": "git", "patch": s.masker.text(&patch) })
        } else {
            json!({ "kind": "none" })
        };
        if let Some(t) = c.text.as_mut() {
            *t = s.masker.text(t);
        }
        crate::log!("chat file read: {} bytes", c.size);
        Ok(files::answer(&rel_s, &real, c, changes))
    }

    // ── timers ───────────────────────────────────────────────────────────

    /// Expire held decisions; park idle chats nobody watches; prune history hourly.
    pub(crate) async fn chat_tick(&mut self) {
        let now = Instant::now();
        let mut expired = vec![];
        let mut park = vec![];
        for (sid, s) in &self.chats.sessions {
            for (id, n) in &s.needs {
                if n.deadline <= now {
                    expired.push((sid.clone(), id.clone()));
                }
            }
            if s.alive
                && s.stopping.is_none()
                && s.meta.turn.is_none()
                && s.needs.is_empty()
                && s.queue.is_empty()
                && !s.attached
                && now.duration_since(s.idle_since) >= self.chats.park_after
            {
                park.push(sid.clone());
            }
        }
        for (sid, id) in expired {
            let n = self.chats.sessions.get_mut(&sid).and_then(|s| s.needs.remove(&id));
            if let Some(n) = &n {
                // Nobody answered: a json-rpc agent is told no (its turn goes on).
                self.chat_rpc_answer(&sid, &n.native["rpc"], "decline");
            }
            if let Some(reply) = n.and_then(|n| n.reply) {
                // Nothing printed: the CLI's own handling decides (structured mode: refused).
                respond(reply, Ok(json!({ "expired": true })), self);
            }
            self.chat_emit(
                &sid,
                ChatBody::NeedsResolved {
                    id,
                    outcome: "expired".into(),
                    by: None,
                    response: Value::Null,
                },
                None,
                0,
            )
            .await;
            self.chat_save(&sid);
        }
        let silent: Vec<(String, &'static str)> = self
            .chats
            .sessions
            .iter()
            .filter_map(|(sid, s)| {
                s.rpc_deadline
                    .filter(|(d, _)| *d <= now && s.alive)
                    .map(|(_, what)| (sid.clone(), what))
            })
            .collect();
        for (sid, what) in silent {
            crate::log!("chat {sid}: the agent did not answer ({what}); stopping it");
            let hid = {
                let s = self.chats.sessions.get_mut(&sid).expect("listed");
                s.rpc_deadline = None;
                s.hid()
            };
            let text = if what == "start" {
                "The agent did not start its conversation in time and was stopped."
            } else {
                "The agent did not stop when asked and was stopped."
            };
            self.chat_notice(&sid, "agent_silent", text.into()).await;
            self.holder.kill_nowait(&hid, crate::platform::sig::SIGKILL);
        }
        for sid in park {
            crate::log!("chat {sid}: idle; parking (it resumes on the next message)");
            self.chat_stop(&sid, Stop::Park);
        }
        // D-C4 "guarded (b)": Auto-approve on a subscription login with nobody watching goes back
        // to "Ask first" (at the end of a running turn) for owners web does not exempt.
        let unattended: Vec<String> = self
            .chats
            .sessions
            .values()
            .filter(|s| s.meta.mode == AUTO_APPROVE && s.meta.status != "closed" && !s.mode_after_turn)
            .map(|s| s.meta.id.clone())
            .filter(|sid| self.unattended_blocked(sid))
            .collect();
        for sid in unattended {
            crate::log!("chat {sid}: nobody watches a subscription chat in Auto-approve; back to Ask first");
            self.chat_set_mode(&sid, "ask_first").await;
            self.chat_notice(
                &sid,
                "unattended_needs_api_key",
                format!("{UNATTENDED_WHY} Auto-approve is off again; it asks before it acts. Turn it back on while you watch."),
            )
            .await;
            self.chat_save(&sid);
        }
        // A chat whose pane is gone (closed, its shell exited, a restart without it): nothing drives it now.
        let orphaned: Vec<String> = self
            .chats
            .sessions
            .values()
            .filter(|s| s.meta.status == "terminal")
            .filter(|s| s.meta.pane_id.as_deref().is_none_or(|p| self.state.pane(p).is_none()))
            .map(|s| s.meta.id.clone())
            .collect();
        for sid in orphaned {
            self.chat_release(&sid, "terminal_closed", "The terminal it continued in was closed.")
                .await;
        }
        if self
            .chats
            .last_prune
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(3600))
        {
            self.chats.last_prune = Some(now);
            self.chat_prune(crate::util::now_ms());
        }
    }

    /// Drop chat history older than 30 days; remove sessions left with none.
    pub(crate) fn chat_prune(&mut self, now_ms: u64) {
        let ids: Vec<String> = self.chats.sessions.keys().cloned().collect();
        for sid in ids {
            let s = self.chats.sessions.get_mut(&sid).expect("listed");
            if s.alive || !s.needs.is_empty() {
                continue;
            }
            match s.log.prune(now_ms) {
                Ok((dropped, 0)) => {
                    let _ = dropped;
                    let dir = s.dir.clone();
                    self.chats.sessions.remove(&sid);
                    let _ = std::fs::remove_dir_all(&dir);
                    crate::log!("chat {sid}: history older than 30 days removed");
                }
                Ok((dropped, _)) if dropped > 0 => {
                    crate::log!("chat {sid}: {dropped} events older than 30 days removed")
                }
                Ok(_) => {}
                Err(e) => crate::log!("chat {sid}: pruning: {e}"),
            }
        }
    }

    /// At startup: reattach to chat children the holder kept; close the
    /// rest (parked), and needs-you items whose hooks died with the old runner.
    pub(crate) async fn chat_adopt(&mut self, held: &std::collections::HashMap<String, Value>) {
        self.chat_prune(crate::util::now_ms());
        let ids: Vec<String> = self.chats.sessions.keys().cloned().collect();
        for sid in ids {
            let (hid, offset, open, status) = {
                let s = &self.chats.sessions[&sid];
                (s.hid(), s.meta.offset, s.meta.open_needs.clone(), s.meta.status.clone())
            };
            for id in open {
                self.chat_emit(
                    &sid,
                    ChatBody::NeedsResolved {
                        id,
                        outcome: "expired".into(),
                        by: Some("runner restart".into()),
                        response: Value::Null,
                    },
                    None,
                    0,
                )
                .await;
            }
            match held.get(&hid) {
                Some(h) if h["exited"].is_null() && !matches!(status.as_str(), "closed" | "terminal") => {
                    crate::log!("chat {sid}: reattaching {hid} from {offset}");
                    let s = self.chats.sessions.get_mut(&sid).expect("listed");
                    s.alive = true;
                    s.pid = h["pid"].as_u64().unwrap_or(0) as u32;
                    // Masking literals come back from the same environment.
                    s.masker = Masker::from_env(
                        std::env::vars()
                            .collect::<Vec<_>>()
                            .iter()
                            .map(|(k, v)| (k.as_str(), v.as_str())),
                    );
                    for (k, v) in &self.launch.effective_shell().env {
                        if mask::is_secret_name(k) {
                            s.masker.add(v);
                        }
                    }
                    s.masker.machine = self.secrets.shared();
                    s.recv_end = offset;
                    // What a json-rpc agent asked the old runner is answered no (its item was just closed as expired).
                    let declined = if s.rpc() {
                        rpc_eng!(s.meta, answer_asked("decline"))
                    } else {
                        vec![]
                    };
                    let _ = self.holder.attach(&hid, offset).await;
                    for w in &declined {
                        self.holder.input(&hid, w);
                    }
                }
                Some(h) => {
                    let code = h["exited"]["code"].as_i64().map(|c| c as i32);
                    let signal = h["exited"]["signal"].as_str().map(str::to_owned);
                    self.chats.sessions.get_mut(&sid).expect("listed").alive = true;
                    self.chat_exit(&hid, code, signal).await;
                }
                None => {
                    let turn_open = self.chats.sessions[&sid].meta.turn.is_some();
                    if turn_open {
                        self.chat_cancel_open(&sid).await;
                        self.chat_emit(
                            &sid,
                            ChatBody::TurnDone {
                                status: "interrupted".into(),
                                error: Some("The machine restarted.".into()),
                                usage: None,
                            },
                            None,
                            0,
                        )
                        .await;
                        self.chats.sessions.get_mut(&sid).expect("listed").meta.turn = None;
                    }
                }
            }
            self.chat_save(&sid);
        }
    }

    // ── methods ──────────────────────────────────────────────────────────

    pub(crate) async fn chat_request(&mut self, method: &str, p: &Value, reply: ReplyTo) {
        // A person acting in a task's chat takes the task over.
        if matches!(method, "chat.send" | "chat.interrupt" | "chat.mode" | "chat.model") {
            if let Some(sid) = p["session_id"].as_str() {
                if self.chats.sessions.contains_key(sid) {
                    self.task_chat_activity(sid);
                }
            }
        }
        let r = match method {
            "chat.start" => self.chat_start(p).await,
            "chat.list" => Ok(self.chat_list()),
            "chat.get" => self.chat_mut(p).map(|s| {
                let needs: Vec<&NeedsItem> = s.needs.values().map(|n| &n.item).collect();
                json!({ "type": "chat_info", "session": s.info(), "needs": needs })
            }),
            "chat.read" => self.chat_read(p),
            "chat.send" => self.chat_send(p).await,
            "chat.interrupt" => self.chat_interrupt(p).await,
            "chat.mode" => self.chat_mode(p).await,
            "chat.model" => self.chat_model(p).await,
            "chat.models" => Ok(self.chat_models()),
            "chat.respond" => self.chat_respond(p).await,
            "chat.handoff" => match self.chat_handoff(p, reply).await {
                Some((reply, r)) => return respond(reply, r, self),
                None => return, // answered when the agent has stopped
            },
            "chat.close" => self.chat_close(p).await,
            "chat.file" => self.chat_file(p).await,
            m => Err(err("unknown_method", format!("no method {m}"))),
        };
        respond(reply, r, self);
    }

    fn chat_list(&self) -> Value {
        let mut list: Vec<&Session> = self.chats.sessions.values().collect();
        list.sort_by(|a, b| b.meta.last_at.cmp(&a.meta.last_at));
        json!({ "type": "chat_list", "sessions": list.iter().map(|s| s.info()).collect::<Vec<_>>() })
    }

    /// What each chat agent on this machine can run on (`chat.models`): whether
    /// it takes a model at all (a plugin `model_flag`), the aliases its plugin
    /// declares, and the models its chats here actually ran on as the CLI
    /// reported them, newest first: a model in `seen` is one this machine's CLI
    /// and login run. A name that is neither may still work (the CLI decides).
    fn chat_models(&self) -> Value {
        let mut agents = Vec::new();
        for p in self.plugins.active() {
            let Some(c) = p.manifest().chat.as_ref() else { continue };
            let id = p.id().to_string();
            let mut seen: BTreeMap<String, (String, u64)> = BTreeMap::new();
            for s in self.chats.sessions.values().filter(|s| s.meta.plugin == id) {
                let Some(m) = s.meta.tr.model.clone().filter(|m| !m.is_empty()) else {
                    continue;
                };
                let e = seen.entry(m).or_default();
                if s.meta.last_at > e.0 {
                    e.0 = s.meta.last_at.clone();
                }
                e.1 += 1;
            }
            let mut seen: Vec<(String, (String, u64))> = seen.into_iter().collect();
            seen.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
            seen.truncate(MODELS_SEEN_MAX);
            let takes = !c.model_flag.is_empty();
            agents.push(json!({
                "agent": id,
                "name": p.manifest().name,
                "takesModel": takes,
                "aliases": if takes { c.model_aliases.clone() } else { Vec::new() },
                "seen": seen.iter().map(|(m, (at, n))| json!({ "model": m, "lastAt": at, "chats": n })).collect::<Vec<_>>(),
            }));
        }
        json!({ "type": "chat_models", "agents": agents })
    }

    fn chat_read(&mut self, p: &Value) -> ApiResult {
        let from = p.get("from_seq").and_then(Value::as_u64).unwrap_or(1).max(1);
        let limit = p
            .get("limit")
            .and_then(Value::as_u64)
            .map_or(200, |n| n.clamp(1, READ_MAX as u64)) as usize;
        let s = self.chat_mut(p)?;
        let events = s.log.read(from, limit);
        Ok(json!({
            "type": "chat_events", "events": events, "firstSeq": s.log.first_seq, "lastSeq": s.log.last_seq,
            "gap": s.log.first_seq > 0 && from < s.log.first_seq,
        }))
    }

    pub(crate) async fn chat_start(&mut self, p: &Value) -> ApiResult {
        self.chat_start_isolated(p, "none").await
    }

    /// chat.start, with the agent run under an isolation mode (an agent task's; never
    /// from the API's own params). The mode was checked by the caller.
    pub(crate) async fn chat_start_isolated(&mut self, p: &Value, isolation: &str) -> ApiResult {
        if let Some(k) = p
            .as_object()
            .and_then(|o| o.keys().find(|k| !CHAT_START_FIELDS.contains(&k.as_str())))
        {
            return Err(err("unknown_field", format!("chat.start does not know the field {k}")));
        }
        let labels = tmuxedo_protocol::chat::parse_chat_labels(p.get("labels")).map_err(|r| err(r.code, r.message))?;
        // A chat's own env (plan chat-start-env): checked by the protocol's rules (the local
        // `tmuxedo api` reaches here without web), set on this chat's agent process only, and
        // refused when this machine's holder cannot keep it (the hello then has no `chat_env`).
        // Never started without it.
        let own_env = match tmuxedo_protocol::chat::parse_chat_env(p.get("env")) {
            Err(r) => return Err(err(r.code, r.message)),
            Ok(Some(e)) => {
                if !self.chat_env_supported() {
                    return Err(err(
                        "feature_missing",
                        format!(
                            "this machine cannot give a chat its own env ({}): its holder is too old; \
                             restart the tmuxedo service (or the machine) to update it, or start the chat without env",
                            tmuxedo_protocol::chat::FEATURE_CHAT_ENV
                        ),
                    ));
                }
                if let Some(n) = e.names().into_iter().find(|n| CHAT_ENV_RESERVED.contains(n)) {
                    return Err(err("env_name_refused", format!("env may not set {n}.")));
                }
                Some(e)
            }
            Ok(None) => None,
        };
        let plugin_id = str_param(p, "agent")
            .unwrap_or(crate::plugin::DEFAULT_PLUGIN)
            .to_string();
        let plugin = self.chat_plugin(&plugin_id)?;
        let c = plugin.manifest().chat.clone().expect("checked");
        let mode = str_param(p, "mode").unwrap_or("ask_first").to_string();
        if c.native_mode(&mode).is_none() {
            return Err(err(
                "invalid_mode",
                format!("{mode} is not a mode of {}", plugin.manifest().name),
            ));
        }
        if mode == AUTO_APPROVE {
            self.auto_approve_gate(p)?;
        }
        let model = chat_model_param(p, &c, plugin.manifest().name.as_str())?
            .or_else(|| self.profile_model(&plugin_id, &c))
            .unwrap_or_default();
        let mcp = mcp::param(p, &c, plugin.manifest().name.as_str())?;
        let cwd = match str_param(p, "cwd") {
            // An existing folder (`~`, `~/…` or absolute): a chat never creates one.
            Some(c) => {
                let c = c.trim();
                let path = if c == "~" {
                    PathBuf::from(&self.opts.home)
                } else if let Some(rest) = c.strip_prefix("~/") {
                    Path::new(&self.opts.home).join(rest)
                } else {
                    PathBuf::from(c)
                };
                if !path.is_absolute() {
                    return Err(err("invalid_cwd", format!("{c} is not ~, ~/… or an absolute path")));
                }
                path.canonicalize()
                    .ok()
                    .filter(|p| p.is_dir())
                    .ok_or_else(|| err("invalid_cwd", format!("{c} is not a directory")))?
                    .to_string_lossy()
                    .into_owned()
            }
            None => self.work_dir(),
        };
        if !Path::new(&cwd).is_dir() {
            return Err(err("invalid_cwd", format!("{cwd} is not a directory")));
        }
        let text = str_param(p, "text").map(str::to_owned);
        if let Some(t) = &text {
            check_text(t)?;
        }
        // Refuse before anything is created: the login kind and the binary.
        let sid = new_session_id();
        let mut env = self.chat_env(&sid, plugin.as_ref(), own_env.as_ref());
        if let Some(o) = &own_env {
            overlay_own_env(&mut env, o);
        }
        let login = self.chat_login(plugin.as_ref(), &env);
        self.chat_login_allowed(plugin.as_ref(), &login)?;
        // The machine's session limit (crate::session_limit): reserved until the agent runs.
        let key = crate::session_limit::chat_key(&sid);
        self.session_gate(&key)?;
        let dir = self.chats.session_dir(&sid);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.session_release(&key);
            return Err(err("internal", e.to_string()));
        }
        let _ = crate::platform::set_mode(&dir, 0o700);
        let now = iso_now();
        let title = str_param(p, "title")
            .map(|t| preview(t, 80))
            .or_else(|| text.as_deref().map(|t| preview(t, 60)))
            .unwrap_or_default();
        let meta = Meta {
            id: sid.clone(),
            plugin: plugin_id,
            cwd,
            mode,
            model,
            mcp,
            login,
            title,
            created_at: now.clone(),
            last_at: now,
            // A json-rpc agent names its own session (the thread): known once it has started.
            vendor_session: if c.transport == JSON_RPC || c.transport == ACP {
                String::new()
            } else {
                uuid_v4()
            },
            status: "parked".into(),
            isolation: if isolation == "none" {
                String::new()
            } else {
                isolation.to_string()
            },
            env_names: own_env
                .as_ref()
                .map(|o| o.names().into_iter().map(str::to_owned).collect())
                .unwrap_or_default(),
            labels,
            ..Meta::default()
        };
        let log = EventLog::open(&dir);
        let mut s = Session::new(meta, log, dir);
        s.save();
        // Its own env's values are masked on this machine (panes, chats, events) while it is open.
        if let Some(o) = &own_env {
            for (k, v) in o.iter() {
                self.secrets.insert(
                    crate::secrets::Source::ChatEnv,
                    &format!("{sid}/{k}"),
                    zeroize::Zeroizing::new(v.as_bytes().to_vec()),
                );
            }
        }
        s.own_env = own_env;
        self.chats.sessions.insert(sid.clone(), s);
        // The title is masked like every event string.
        if let Some(s) = self.chats.sessions.get_mut(&sid) {
            s.masker = Masker::from_env(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
            for (_, v) in s.own_env.iter().flat_map(|o| o.iter()) {
                s.masker.add(v);
            }
            s.masker.machine = self.secrets.shared();
            s.meta.title = s.masker.text(&s.meta.title);
        }
        if let Err(e) = self.chat_spawn(&sid).await {
            // Nothing was started: no session left behind, and its slot is free again.
            self.chat_env_forget(&sid);
            if let Some(s) = self.chats.sessions.remove(&sid) {
                let _ = std::fs::remove_dir_all(&s.dir);
            }
            self.session_release(&key);
            return Err(e);
        }
        self.sessions_sync().await;
        let mut sent = Value::Null;
        if let Some(t) = text {
            sent = self
                .chat_send_text(&sid, &t, str_param(p, "client_msg_id"), str_param(p, "by"))
                .await?;
        }
        self.chat_save(&sid);
        let s = &self.chats.sessions[&sid];
        Ok(json!({ "type": "chat_info", "session": s.info(), "sent": sent }))
    }

    async fn chat_send(&mut self, p: &Value) -> ApiResult {
        let text = str_param(p, "text")
            .ok_or_else(|| err("invalid_params", "text is required"))?
            .to_string();
        check_text(&text)?;
        let sid = self.chat_mut(p)?.meta.id.clone();
        let r = self
            .chat_send_text(&sid, &text, str_param(p, "client_msg_id"), str_param(p, "by"))
            .await;
        self.chat_save(&sid);
        r
    }

    /// A queued prompt (crate::queued): sent as the owner's message, deduplicated by
    /// `client_msg_id`, and saved at once.
    pub(crate) async fn chat_send_queued(&mut self, sid: &str, text: &str, client_msg_id: &str) -> ApiResult {
        check_text(text)?;
        let r = self.chat_send_text(sid, text, Some(client_msg_id), None).await;
        self.chat_save(sid);
        r
    }

    async fn chat_send_text(
        &mut self,
        sid: &str,
        text: &str,
        client_msg_id: Option<&str>,
        by: Option<&str>,
    ) -> ApiResult {
        let client_msg_id = client_msg_id.map(|c| claude::cut(c, 64));
        {
            let s = self
                .chats
                .sessions
                .get(sid)
                .ok_or_else(|| err("chat_not_found", "no such chat"))?;
            match s.meta.status.as_str() {
                "closed" => return Err(err("chat_closed", "this chat is closed")),
                "terminal" => {
                    return Err(err(
                        "chat_in_terminal",
                        "this conversation continues in a terminal; use \"Back to chat\" (chat.handoff to chat) first",
                    ))
                }
                _ => {}
            }
            if let Some(c) = &client_msg_id {
                if let Some((_, seq)) = s.recent.iter().find(|(id, _)| id == c) {
                    return Ok(json!({ "type": "chat_sent", "seq": seq, "duplicate": true }));
                }
            }
        }
        if let Some(pane) = self.chats.sessions[sid].meta.handoff_from.clone() {
            // The chat shows a turn still running in a terminal: the message waits for it,
            // unless that pane is gone.
            if self.state.pane(&pane).is_none() {
                self.chat_pane_turn_over(&pane, true).await;
            }
        }
        if !self.chats.sessions[sid].alive && self.chats.sessions[sid].meta.handoff_from.is_none() {
            // A parked chat starting again is a session again: it meets the limit.
            let key = crate::session_limit::chat_key(sid);
            self.session_gate(&key)?;
            if let Err(e) = self.chat_spawn(sid).await {
                self.session_release(&key);
                return Err(e);
            }
        }
        let queued = {
            let s = &self.chats.sessions[sid];
            // A CLI that is stopping (a mode change restarts it) would lose the line: it goes
            // out from the queue once the agent has exited and started again.
            s.meta.turn.is_some() || !s.needs.is_empty() || !s.queue.is_empty() || s.stopping.is_some()
        };
        let message_id = format!("u{}", &crate::util::random_id()[..12]);
        if !queued {
            let s = self.chats.sessions.get_mut(sid).expect("checked");
            s.meta.turns += 1;
            s.meta.turn = Some(format!("t{}", s.meta.turns));
        }
        self.chat_emit(
            sid,
            ChatBody::MessageUser {
                message_id,
                text: text.to_string(),
                attachments: vec![],
                by: by.map(|b| claude::cut(b, 120)),
                client_msg_id: client_msg_id.clone(),
                queued,
            },
            None,
            0,
        )
        .await;
        let seq = self.chats.sessions[sid].log.last_seq;
        {
            let s = self.chats.sessions.get_mut(sid).expect("checked");
            if let Some(c) = client_msg_id {
                s.recent.push_back((c, seq));
                if s.recent.len() > RECENT_IDS {
                    s.recent.pop_front();
                }
            }
            if s.meta.title.is_empty() {
                s.meta.title = s.masker.text(&preview(text, 60));
            }
            if queued {
                s.queue.push_back(text.to_string());
            }
        }
        if !queued {
            self.chat_write_turn(sid, text).await;
        }
        Ok(json!({ "type": "chat_sent", "seq": seq, "queued": queued }))
    }

    /// A queued message's turn starts (its message.user was already sent).
    async fn chat_deliver(&mut self, sid: &str, text: &str) {
        {
            let Some(s) = self.chats.sessions.get_mut(sid) else {
                return;
            };
            s.meta.turns += 1;
            s.meta.turn = Some(format!("t{}", s.meta.turns));
        }
        self.chat_write_turn(sid, text).await;
    }

    async fn chat_write_turn(&mut self, sid: &str, text: &str) {
        self.last_used = std::time::Instant::now();
        // Checkpoints (crate::checkpoint): the folder is recorded before the
        // agent sees the message, off the loop; the turn goes on from
        // `Internal::ChatCheckpointed`.
        if let Some(work) = self.checkpoint_turn(tmuxedo_protocol::checkpoint::Target::Chat(sid.to_string())) {
            let turn = self.chats.sessions[sid].meta.turn.clone();
            let (tx, sid, text) = (self.internal_tx.clone(), sid.to_string(), text.to_string());
            tokio::spawn(async move {
                work.await;
                let _ = tx.send(crate::daemon::Internal::ChatCheckpointed { sid, turn, text });
            });
            return;
        }
        self.chat_write_turn_now(sid, text).await;
    }

    /// A turn whose checkpoint is done: unless it was stopped meanwhile.
    pub(crate) async fn chat_checkpointed(&mut self, sid: &str, turn: Option<String>, text: &str) {
        if self.chats.sessions.get(sid).is_some_and(|s| s.meta.turn == turn) {
            self.chat_write_turn_now(sid, text).await;
        }
    }

    async fn chat_write_turn_now(&mut self, sid: &str, text: &str) {
        // Before the agent sees the message: what the work folder looks like (the turn-end scan).
        let cwd = self.chats.sessions[sid].meta.cwd.clone();
        let base = files::git_snapshot(Path::new(&cwd)).await;
        let (hid, line) = {
            let s = self.chats.sessions.get_mut(sid).expect("checked");
            s.idle_since = Instant::now();
            s.scan_base = base;
            s.turn_files.clear();
            let lines = if s.rpc() {
                rpc_eng!(s.meta, send(text))
            } else {
                vec![claude::user_line(text, s.meta.tr.vendor_session.as_deref())]
            };
            (s.hid(), lines)
        };
        for l in &line {
            self.holder.input(&hid, l);
        }
        self.chat_emit(sid, ChatBody::TurnStarted {}, None, 0).await;
    }

    async fn chat_interrupt(&mut self, p: &Value) -> ApiResult {
        let s = self.chat_mut(p)?;
        let sid = s.meta.id.clone();
        if s.meta.turn.is_none() || !s.alive {
            return Ok(json!({ "type": "chat_interrupt", "interrupted": false }));
        }
        s.meta.tr.interrupting = true;
        let hid = s.hid();
        // A json-rpc agent is asked to stop its turn (what it asked is withdrawn first); it stays up.
        let asked = s.rpc().then(|| {
            let mut l = rpc_eng!(s.meta, answer_asked("cancel"));
            l.extend(rpc_eng!(s.meta, interrupt()));
            l
        });
        if asked.is_some() {
            s.rpc_deadline = Some((Instant::now() + RPC_INTERRUPT, "stop"));
        }
        let needs: Vec<(String, Option<ReplyTo>)> = std::mem::take(&mut s.needs)
            .into_iter()
            .map(|(k, n)| (k, n.reply))
            .collect();
        // SIGINT ends the turn (design §2.1.1); the CLI may also exit, and the
        // next message resumes the session.
        match asked {
            Some(lines) => lines.iter().for_each(|l| self.holder.input(&hid, l)),
            None => self.holder.kill_nowait(&hid, crate::platform::sig::SIGINT),
        }
        for (id, reply) in needs {
            if let Some(r) = reply {
                respond(r, Ok(json!({})), self);
            }
            self.chat_emit(
                &sid,
                ChatBody::NeedsResolved {
                    id,
                    outcome: "cancelled".into(),
                    by: None,
                    response: Value::Null,
                },
                None,
                0,
            )
            .await;
        }
        self.chat_save(&sid);
        Ok(json!({ "type": "chat_interrupt", "interrupted": true }))
    }

    async fn chat_mode(&mut self, p: &Value) -> ApiResult {
        let mode = str_param(p, "mode")
            .ok_or_else(|| err("invalid_params", "mode is required"))?
            .to_string();
        let (sid, plugin) = {
            let s = self.chat_mut(p)?;
            (s.meta.id.clone(), s.meta.plugin.clone())
        };
        let plugin = self.chat_plugin(&plugin)?;
        if plugin
            .manifest()
            .chat
            .as_ref()
            .and_then(|c| c.native_mode(&mode))
            .is_none()
        {
            return Err(err(
                "invalid_mode",
                format!("{mode} is not a mode of {}", plugin.manifest().name),
            ));
        }
        if mode == AUTO_APPROVE {
            self.auto_approve_gate(p)?;
            if let Some(e) = self.unattended_refusal(&sid) {
                return Err(e);
            }
        }
        let busy = self.chat_set_mode(&sid, &mode).await;
        self.chat_save(&sid);
        Ok(json!({ "type": "chat_mode", "mode": mode, "applies": if busy { "after_turn" } else { "next_message" } }))
    }

    /// D-C4 "guarded (b)": a subscription login may not run unattended unless web
    /// allows it for the owner (admins). Auto-approve counts as unattended when
    /// nobody watches the chat.
    fn unattended_blocked(&self, sid: &str) -> bool {
        let Some(s) = self.chats.sessions.get(sid) else {
            return false;
        };
        !self.chats.unattended_allowed
            && s.meta.login == "subscription"
            && !s.attached
            && s.unwatched_since
                .is_none_or(|t| t.elapsed() >= self.chats.unwatched_grace)
    }

    fn unattended_refusal(&self, sid: &str) -> Option<ApiErr> {
        self.unattended_blocked(sid).then(|| {
            err(
                "unattended_needs_api_key",
                format!("{UNATTENDED_WHY} Open the chat to turn it on while you watch, or add an API key."),
            )
        })
    }

    /// Auto-approve needs web's policy to allow it for the owner and a fresh
    /// step-up (`fresh_stepup`, set by web only: never a token, never a socket client).
    fn auto_approve_gate(&self, p: &Value) -> Result<(), ApiErr> {
        if !self.chats.auto_approve_allowed {
            return Err(err(
                "auto_approve_forbidden",
                "Auto-approve is turned off for this account by an admin.",
            ));
        }
        if p.get("fresh_stepup").and_then(Value::as_bool) != Some(true) {
            return Err(err(
                "stepup_required",
                "Auto-approve needs a fresh confirmation (within 5 minutes); confirm it's you and try again",
            ));
        }
        Ok(())
    }

    /// Change a chat's mode: `session.mode`, then the CLI restarts with it at
    /// the next turn boundary (it takes its mode at start). Returns whether a
    /// turn is running (the change applies after it).
    async fn chat_set_mode(&mut self, sid: &str, mode: &str) -> bool {
        let (changed, busy) = {
            let Some(s) = self.chats.sessions.get_mut(sid) else {
                return false;
            };
            let changed = s.meta.mode != mode;
            s.meta.mode = mode.to_string();
            (changed, s.meta.turn.is_some())
        };
        if changed {
            let model = self.chats.sessions[sid].meta.tr.model.clone();
            self.chat_emit(
                sid,
                ChatBody::SessionMode {
                    mode: mode.to_string(),
                    model,
                },
                None,
                0,
            )
            .await;
            if busy {
                self.chats.sessions.get_mut(sid).expect("checked").mode_after_turn = true;
            } else {
                self.chat_stop(sid, Stop::Park);
            }
            crate::log!("chat {sid}: mode {mode}");
        }
        busy
    }

    /// Change a chat's model: `session.mode` carrying the new model (every
    /// client already reads `model` from it), then the CLI restarts with it at
    /// the next turn boundary, like a mode change.
    async fn chat_model(&mut self, p: &Value) -> ApiResult {
        let (sid, plugin) = {
            let s = self.chat_mut(p)?;
            (s.meta.id.clone(), s.meta.plugin.clone())
        };
        let plugin = self.chat_plugin(&plugin)?;
        let c = plugin.manifest().chat.clone().expect("checked");
        let model = chat_model_param(p, &c, plugin.manifest().name.as_str())?
            .ok_or_else(|| err("invalid_params", "model is required"))?;
        let (changed, busy, mode) = {
            let s = self.chats.sessions.get_mut(&sid).expect("checked");
            let changed = s.meta.model != model;
            s.meta.model = model.clone();
            if changed {
                // The CLI reports the model it runs once it has restarted.
                s.meta.tr.model = Some(model.clone());
            }
            (changed, s.meta.turn.is_some(), s.meta.mode.clone())
        };
        if changed {
            self.chat_emit(
                &sid,
                ChatBody::SessionMode {
                    mode,
                    model: Some(model.clone()),
                },
                None,
                0,
            )
            .await;
            if busy {
                self.chats.sessions.get_mut(&sid).expect("checked").model_after_turn = true;
            } else {
                self.chat_stop(&sid, Stop::Park);
            }
            crate::log!("chat {sid}: model {model}");
        }
        self.chat_save(&sid);
        Ok(json!({ "type": "chat_model", "model": model, "applies": if busy { "after_turn" } else { "next_message" } }))
    }

    pub(crate) async fn chat_respond(&mut self, p: &Value) -> ApiResult {
        let need = str_param(p, "need_id")
            .ok_or_else(|| err("invalid_params", "need_id is required"))?
            .to_string();
        let response: claude::Response = serde_json::from_value(p.get("response").cloned().unwrap_or(Value::Null))
            .map_err(|_| err("invalid_params", "response must be {kind, message?, answers?}"))?;
        let by = str_param(p, "by").map(|b| claude::cut(b, 120));
        let fresh = p.get("fresh_stepup").and_then(Value::as_bool).unwrap_or(false);
        let sid = self.chat_mut(p)?.meta.id.clone();
        let s = self.chats.sessions.get_mut(&sid).expect("checked");
        let rpc = s.rpc();
        let Some(open) = s.needs.get(&need) else {
            return Ok(json!({ "type": "chat_respond", "outcome": "stale" }));
        };
        let acp_engine = s.meta.engine == ACP;
        let out = if rpc && acp_engine {
            json!(acp::decision(&open.item, &response).map_err(|(c, m)| err(c, m))?)
        } else if rpc {
            json!(codex::decision(&open.item, &response).map_err(|(c, m)| err(c, m))?)
        } else {
            claude::reply(&open.item, &open.native, &response).map_err(|(c, m)| err(c, m))?
        };
        if open.item.risk == "high" && !fresh && response.kind != "deny" {
            return Err(err(
                "stepup_required",
                "a high-risk action needs a fresh confirmation (within 5 minutes); confirm it's you and answer again",
            ));
        }
        let open = s.needs.remove(&need).expect("checked");
        if response.kind == "deny" {
            // The call this was about did not run: its result is `denied`, not `failed`.
            s.meta.tr.deny(&open.native);
        }
        if rpc && acp_engine {
            // An ACP agent's question or plan carries what was picked, not only a word.
            let said = acp::by_index(&open.item, &response);
            self.chat_rpc_answer_with(&sid, &open.native["rpc"], out.as_str().unwrap_or("decline"), &said);
        } else if rpc {
            // The answer goes back on the channel the question came on, by its request id.
            self.chat_rpc_answer(&sid, &open.native["rpc"], out.as_str().unwrap_or("decline"));
        }
        if let Some(r) = open.reply {
            respond(r, Ok(json!({ "output": out })), self);
        }
        crate::log!("chat {sid}: answered {need} ({})", response.kind);
        // What was answered, without free text beyond a short form (masked anyway).
        let mut shown = json!({ "kind": response.kind });
        if let Some(m) = &response.message {
            shown["message"] = json!(claude::cut(m, 2000));
        }
        if let Some(a) = &response.answers {
            shown["answers"] = Value::Object(a.clone());
        }
        self.chat_emit(
            &sid,
            ChatBody::NeedsResolved {
                id: need,
                outcome: "answered".into(),
                by,
                response: shown,
            },
            None,
            0,
        )
        .await;
        self.chat_save(&sid);
        Ok(json!({ "type": "chat_respond", "outcome": "accepted" }))
    }

    pub(crate) async fn chat_close(&mut self, p: &Value) -> ApiResult {
        let s = self.chat_mut(p)?;
        let sid = s.meta.id.clone();
        if s.meta.status == "closed" {
            return Ok(json!({ "type": "ok" }));
        }
        s.queue.clear();
        if s.alive {
            self.chat_stop(&sid, Stop::Close);
        } else {
            self.chat_emit(
                &sid,
                ChatBody::SessionClosed {
                    reason: "closed".into(),
                },
                None,
                0,
            )
            .await;
            if let Some(s) = self.chats.sessions.get_mut(&sid) {
                s.meta.status = "closed".into();
            }
            self.chat_env_forget(&sid);
        }
        self.chat_save(&sid);
        self.chat_offers_changed().await;
        Ok(json!({ "type": "ok" }))
    }

    /// `chat.handoff {to: terminal | chat}` (design §5.1). Returns the reply
    /// to send now, or None when it is sent once the agent has stopped.
    async fn chat_handoff(&mut self, p: &Value, reply: ReplyTo) -> Option<(ReplyTo, ApiResult)> {
        match str_param(p, "to") {
            Some("terminal") => {
                let s = match self.chat_mut(p) {
                    Ok(s) => s,
                    Err(e) => return Some((reply, Err(e))),
                };
                let sid = s.meta.id.clone();
                if matches!(s.meta.status.as_str(), "closed" | "terminal") {
                    return Some((
                        reply,
                        Err(err("chat_not_active", format!("this chat is {}", s.meta.status))),
                    ));
                }
                if !s.meta.isolation.is_empty() {
                    // A terminal runs the agent as this machine's user: outside its isolation.
                    return Some((
                        reply,
                        Err(err(
                            "isolation_unavailable",
                            format!("this chat runs under {} isolation and stays a chat", s.meta.isolation),
                        )),
                    ));
                }
                if !s.meta.env_names.is_empty() {
                    // A terminal runs the agent with the machine's own env and login, not its caller's.
                    return Some((
                        reply,
                        Err(err(
                            "chat_env_stays_chat",
                            "this chat runs with its own env and stays a chat",
                        )),
                    ));
                }
                if !s.meta.started {
                    return Some((
                        reply,
                        Err(err(
                            "chat_not_started",
                            "send a first message before opening the chat in a terminal",
                        )),
                    ));
                }
                if s.meta.handoff_from.is_some() {
                    return Some((
                        reply,
                        Err(err(
                            "turn_running",
                            "the terminal's turn is still running; it continues there",
                        )),
                    ));
                }
                if s.meta.turn.is_some() && p.get("stop").and_then(Value::as_bool) != Some(true) {
                    return Some((
                        reply,
                        Err(err(
                            "turn_running",
                            "available when it finishes (or stop the turn first: stop=true)",
                        )),
                    ));
                }
                if s.alive {
                    if s.meta.turn.is_some() {
                        s.meta.tr.interrupting = true;
                    }
                    s.pending = Some(reply);
                    self.chat_stop(&sid, Stop::Handoff);
                    return None;
                }
                let r = self.chat_to_terminal(&sid).await;
                Some((reply, r))
            }
            Some("chat") => Some((reply, self.chat_from_terminal(p).await)),
            _ => Some((reply, Err(err("invalid_params", "to must be terminal or chat")))),
        }
    }

    /// Open a pane resuming the session (`[resume]` of the plugin) and mark the chat as continuing there.
    async fn chat_to_terminal(&mut self, sid: &str) -> ApiResult {
        let (plugin, vendor, cwd, title) = {
            let s = self
                .chats
                .sessions
                .get(sid)
                .ok_or_else(|| err("chat_not_found", "no such chat"))?;
            (
                s.meta.plugin.clone(),
                s.meta.vendor_session.clone(),
                s.meta.cwd.clone(),
                s.meta.title.clone(),
            )
        };
        let chat_plugin = self.chat_plugin(&plugin)?;
        let kind = chat_plugin.agent_label().to_string();
        let shim = self.shim_dir.clone().unwrap_or_default();
        // What the chat showed and wrote so far: the terminal's turns are the lines after it.
        let transcript = self.chat_transcript_mark(sid);
        let fresh = transcript.as_deref().is_some_and(|t| !transcript::has_conversation(t));
        let argv = match fresh.then(|| chat_plugin.new_session_command(&shim, &vendor)).flatten() {
            Some(cmd) => crate::plugin::run_then_shell(&self.shell, &cmd),
            None => crate::inject::resume_argv_with(&self.plugins, &self.shell, &shim, &kind, &vendor, None),
        };
        let label = if title.is_empty() {
            None
        } else {
            Some(preview(&title, 40))
        };
        let (_, _, pane) = self.state.create_workspace(&cwd, label, argv, Default::default());
        if let Some(rec) = self.state.pane_mut(&pane) {
            rec.meta.kind = Some(kind);
            rec.meta.session_id = Some(vendor);
            rec.meta.cwd_was_repo = crate::inject::is_repo(&cwd);
        }
        self.spawn_pane(&pane, None);
        let _ = self.focus_pane_for_chat(&pane).await;
        self.commit_topology().await;
        {
            let s = self.chats.sessions.get_mut(sid).expect("checked");
            s.meta.status = "terminal".into();
            s.meta.pane_id = Some(pane.clone());
        }
        self.chat_emit(
            sid,
            ChatBody::SessionHandoff {
                to: "terminal".into(),
                pane_id: Some(pane.clone()),
            },
            None,
            0,
        )
        .await;
        self.chat_save(sid);
        crate::log!("chat {sid}: continues in the terminal ({pane})");
        let s = &self.chats.sessions[sid];
        Ok(json!({ "type": "chat_handoff", "paneId": pane, "session": s.info() }))
    }

    async fn focus_pane_for_chat(&mut self, pane: &str) -> Result<bool, ApiErr> {
        Ok(self.state.focus_pane(pane)?)
    }

    /// Terminal → chat: the pane's agent must be idle; the pane closes and
    /// the chat resumes the same session id at the next message.
    async fn chat_from_terminal(&mut self, p: &Value) -> ApiResult {
        let existing = str_param(p, "session_id").map(str::to_owned);
        let pane = match (str_param(p, "pane_id"), &existing) {
            (Some(pane), _) => pane.to_string(),
            (None, Some(sid)) => self
                .chats
                .sessions
                .get(sid)
                .ok_or_else(|| err("chat_not_found", format!("no chat {sid}")))?
                .meta
                .pane_id
                .clone()
                .ok_or_else(|| err("invalid_params", "this chat is not in a terminal; give pane_id"))?,
            (None, None) => return Err(err("invalid_params", "pane_id or session_id is required")),
        };
        let rec = self
            .state
            .pane(&pane)
            .ok_or_else(|| err("pane_not_found", format!("no pane {pane}")))?
            .clone();
        let vendor = rec
            .meta
            .session_id
            .clone()
            .ok_or_else(|| err("no_agent_session", "this pane has no agent session to open as a chat"))?;
        let kind = rec.meta.kind.clone().unwrap_or_default();
        let plugin = self
            .plugins
            .by_label(&kind)
            .ok_or_else(|| err("chat_not_supported", format!("{kind} has no chat mode")))?;
        let plugin_id = plugin.id().to_string();
        self.chat_plugin(&plugin_id)?;
        let status = self.panes.get(&pane).map(|rt| rt.track.effective);
        let busy = matches!(
            status,
            Some(tmuxedo_protocol::frames::AgentStatus::Working | tmuxedo_protocol::frames::AgentStatus::Blocked)
        );
        // The agent's own transcript: the terminal's turns are shown from it, and it says
        // whether there is a conversation to resume yet.
        let found = self.chat_transcript_find(&plugin_id, &vendor, rec.meta.session_path.as_deref());
        if busy && found.is_none() {
            return Err(err("agent_busy", "available when it finishes"));
        }
        // A session a chat already holds (it was a chat before, or `--resume` / `--continue`
        // reopened it in this pane): continue that chat, history and all.
        let existing = existing.or_else(|| self.chat_by_vendor(&plugin_id, &vendor));
        let (sid, adopted) = match existing {
            Some(sid) => {
                let s = self
                    .chats
                    .sessions
                    .get(&sid)
                    .ok_or_else(|| err("chat_not_found", format!("no chat {sid}")))?;
                if s.meta.vendor_session != vendor {
                    return Err(err("session_mismatch", "that pane runs a different agent session"));
                }
                if s.meta.handoff_from.as_deref() == Some(pane.as_str()) {
                    // Already showing this pane's turn.
                    return Ok(json!({ "type": "chat_info", "session": s.info() }));
                }
                (sid, false)
            }
            None => {
                // Adopt the pane's session as a new chat (login checked at its first start).
                let env = self.chat_env("x", plugin.as_ref(), None);
                let login = self.chat_login(plugin.as_ref(), &env);
                self.chat_login_allowed(plugin.as_ref(), &login)?;
                let sid = new_session_id();
                let dir = self.chats.session_dir(&sid);
                std::fs::create_dir_all(&dir).map_err(|e| err("internal", e.to_string()))?;
                let now = iso_now();
                let meta = Meta {
                    id: sid.clone(),
                    plugin: plugin_id,
                    cwd: rec.pane.cwd.clone(),
                    mode: "ask_first".into(),
                    login,
                    title: rec.pane.label.clone().unwrap_or_default(),
                    created_at: now.clone(),
                    last_at: now,
                    vendor_session: vendor.clone(),
                    started: true,
                    status: "parked".into(),
                    ..Meta::default()
                };
                let mut s = Session::new(meta, EventLog::open(&dir), dir);
                s.save();
                self.chats.sessions.insert(sid.clone(), s);
                (sid, true)
            }
        };
        // Which part of the transcript is new: all of it for a session the chat never had, the
        // lines after what it showed or wrote itself otherwise. A chat that never knew where its
        // session is kept cannot tell its own turns from the terminal's: it says so instead.
        let unknown = {
            let s = self.chats.sessions.get_mut(&sid).expect("checked");
            match &found {
                Some(path) if adopted || s.meta.transcript == *path => {
                    s.meta.transcript = path.clone();
                    false
                }
                Some(path) => {
                    s.meta.transcript = path.clone();
                    s.meta.transcript_read = transcript::len(path);
                    true
                }
                None => true,
            }
        };
        if !busy {
            // The pane's agent ends; the CLI keeps the conversation under its id.
            self.chat_close_pane(&pane).await;
        }
        {
            let s = self.chats.sessions.get_mut(&sid).expect("checked");
            s.meta.status = "parked".into();
            s.meta.pane_id = None;
            s.meta.started = true;
            if busy {
                s.meta.handoff_from = Some(pane.clone());
            }
        }
        self.chat_emit(
            &sid,
            ChatBody::SessionHandoff {
                to: "chat".into(),
                pane_id: Some(pane.clone()),
            },
            None,
            0,
        )
        .await;
        if unknown {
            self.chat_notice(
                &sid,
                "terminal_turns",
                "Turns taken in the terminal are not shown here; the agent remembers them.".into(),
            )
            .await;
        }
        if busy {
            // Mid-turn: the chat shows the turn so far, working, and takes over when it ends
            // (`chat_pane_turn_over`); a message sent meanwhile waits for it.
            self.chat_import(&sid, None).await;
            if self.chats.sessions[&sid].meta.turn.is_none() {
                self.chat_import_turn_open(&sid).await;
            }
            crate::log!("chat {sid}: shows the turn running in {pane}");
        } else {
            self.chat_import(&sid, Some("completed")).await;
        }
        self.chat_save(&sid);
        self.chat_offers_changed().await;
        let s = &self.chats.sessions[&sid];
        Ok(json!({ "type": "chat_info", "session": s.info() }))
    }

    /// Close a pane whose agent session a chat takes (its CLI keeps the conversation).
    async fn chat_close_pane(&mut self, pane: &str) {
        if let Ok(closed) = self.state.close_pane(pane) {
            self.kill_panes(&closed.panes);
            self.emit_closed(&closed);
            if self.state.workspaces.is_empty() {
                self.ensure_a_pane();
            }
            self.commit_topology().await;
        }
    }

    // ── the agent's own transcript (chat/transcript.rs) ──────────────────

    /// The folder the agent keeps its transcripts under, as *the agent* sees it: the config
    /// folder named in the shell env this runner hands it, else the home it launches agents in.
    /// The runner's own environment is only the last resort — a runner started as a service does
    /// not share the agent's `$HOME`, and reading its own made every handoff report that the
    /// terminal's turns were lost when in fact the transcript was simply looked for elsewhere.
    fn chat_transcript_dir(&self) -> Option<PathBuf> {
        self.chat_claude_dirs().map(|(d, _)| d)
    }

    /// Claude Code's config folder and its `.claude.json` as the agent sees them:
    /// `$CLAUDE_CONFIG_DIR` (and the `.claude.json` in it), else `~/.claude` and `~/.claude.json`.
    fn chat_claude_dirs(&self) -> Option<(PathBuf, PathBuf)> {
        let from_agent = |k: &str| {
            self.launch
                .effective_shell()
                .env
                .get(k)
                .filter(|v| !v.is_empty())
                .cloned()
        };
        let own = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(d) = from_agent("CLAUDE_CONFIG_DIR").or_else(|| own("CLAUDE_CONFIG_DIR")) {
            let d = PathBuf::from(d);
            let j = d.join(".claude.json");
            return Some((d, j));
        }
        let home = PathBuf::from(
            from_agent("HOME")
                .or_else(|| Some(self.opts.home.clone()).filter(|h| !h.is_empty()))
                .or_else(|| own("HOME"))?,
        );
        Some((home.join(".claude"), home.join(".claude.json")))
    }

    /// [`Self::chat_claude_dirs`] for [`mcp::resolve`] (an unknown home: names are found nowhere).
    fn chat_claude_files(&self) -> mcp::ClaudeFiles {
        let (config_dir, claude_json) = self.chat_claude_dirs().unwrap_or_default();
        mcp::ClaudeFiles {
            claude_json,
            config_dir,
        }
    }

    /// The transcript of agent session `vendor` of plugin `plugin_id`, if its chat reads one:
    /// the file a hook named (`hint`), else the one where the agent keeps it
    /// (`claude-jsonl`: [`Self::chat_transcript_dir`], `projects/*/<id>.jsonl`).
    fn chat_transcript_find(&self, plugin_id: &str, vendor: &str, hint: Option<&str>) -> Option<String> {
        let p = self.chat_plugin(plugin_id).ok()?;
        if p.manifest().chat.as_ref()?.transcript != transcript::CLAUDE_JSONL {
            return None;
        }
        if let Some(h) = hint.filter(|h| transcript::valid_path(h, vendor)) {
            return Some(h.to_string());
        }
        let base = self.chat_transcript_dir()?;
        std::fs::read_dir(base.join("projects"))
            .ok()?
            .flatten()
            .take(10_000)
            .filter_map(|e| e.path().join(format!("{vendor}.jsonl")).to_str().map(str::to_owned))
            .find(|p| transcript::valid_path(p, vendor) && Path::new(p).is_file())
    }

    /// The chat's session leaves for a terminal: what it has shown or written so far is marked
    /// read (the terminal's turns are the lines after). The transcript's path, when known.
    fn chat_transcript_mark(&mut self, sid: &str) -> Option<String> {
        let (plugin, vendor, known) = {
            let m = &self.chats.sessions.get(sid)?.meta;
            (m.plugin.clone(), m.vendor_session.clone(), m.transcript.clone())
        };
        let path = self.chat_transcript_find(&plugin, &vendor, Some(known.as_str()).filter(|k| !k.is_empty()))?;
        let s = self.chats.sessions.get_mut(sid)?;
        s.meta.transcript_read = transcript::len(&path);
        s.meta.transcript = path.clone();
        Some(path)
    }

    /// A hook in `pane` named its session's transcript: a chat continuing there that did not
    /// know it yet marks it read from here on (its own turns are already shown).
    pub(crate) fn chat_pane_transcript(&mut self, pane: &str, vendor: Option<&str>, path: &str) {
        for s in self.chats.sessions.values_mut() {
            let m = &mut s.meta;
            if m.status == "terminal"
                && m.pane_id.as_deref() == Some(pane)
                && vendor.is_none_or(|v| v == m.vendor_session)
                && m.transcript != path
                && transcript::valid_path(path, &m.vendor_session)
            {
                m.transcript = path.to_string();
                m.transcript_read = transcript::len(path);
                s.save();
            }
        }
    }

    /// Show what the transcript says since the chat last read it: each prompt typed in the
    /// terminal opens a turn (its words, `turn.started`), the agent's messages and calls follow.
    /// `end`: the last turn is over (`turn.done` with that status); None leaves it running.
    async fn chat_import(&mut self, sid: &str, end: Option<&str>) {
        let Some(s) = self.chats.sessions.get_mut(sid) else {
            return;
        };
        let ok = self
            .plugins
            .get(&s.meta.plugin)
            .and_then(|p| {
                p.manifest()
                    .chat
                    .as_ref()
                    .map(|c| c.transcript == transcript::CLAUDE_JSONL)
            })
            .unwrap_or(false);
        let path = s.meta.transcript.clone();
        if ok && !path.is_empty() && transcript::valid_path(&path, &s.meta.vendor_session) {
            if let Some((bytes, at, skipped)) = transcript::read_from(&path, s.meta.transcript_read) {
                s.meta.import_tr.now_ms = crate::util::now_ms();
                let items = transcript::translate(&bytes, &mut s.meta.import_tr);
                s.meta.transcript_read = at;
                if skipped {
                    self.chat_notice(
                        sid,
                        "earlier_turns",
                        "Earlier turns taken in the terminal are not shown here; the agent remembers them.".into(),
                    )
                    .await;
                }
                for it in items {
                    match it {
                        transcript::Item::Prompt(text) => {
                            self.chat_import_turn_end(sid, "completed").await;
                            self.chat_import_turn_open_with(sid, Some(text)).await;
                        }
                        transcript::Item::Emit(e) => {
                            if self.chats.sessions[sid].meta.turn.is_none() {
                                self.chat_import_turn_open(sid).await;
                            }
                            self.chat_emit(sid, e.body, e.agent_path, 0).await;
                        }
                    }
                }
            }
        }
        if let Some(status) = end {
            self.chat_import_turn_end(sid, status).await;
        }
    }

    async fn chat_import_turn_open(&mut self, sid: &str) {
        self.chat_import_turn_open_with(sid, None).await;
    }

    /// A turn taken in the terminal begins (with its prompt, when the transcript has it).
    async fn chat_import_turn_open_with(&mut self, sid: &str, prompt: Option<String>) {
        {
            let Some(s) = self.chats.sessions.get_mut(sid) else {
                return;
            };
            s.meta.turns += 1;
            s.meta.turn = Some(format!("t{}", s.meta.turns));
        }
        if let Some(text) = prompt {
            self.chat_emit(
                sid,
                ChatBody::MessageUser {
                    message_id: format!("u{}", &crate::util::random_id()[..12]),
                    text,
                    attachments: vec![],
                    by: None,
                    client_msg_id: None,
                    queued: false,
                },
                None,
                0,
            )
            .await;
        }
        self.chat_emit(sid, ChatBody::TurnStarted {}, None, 0).await;
    }

    /// The terminal's turn shown in the chat is over.
    async fn chat_import_turn_end(&mut self, sid: &str, status: &str) {
        let open = {
            let Some(s) = self.chats.sessions.get_mut(sid) else {
                return;
            };
            if s.meta.turn.is_none() {
                return;
            }
            if status == "completed" {
                vec![]
            } else {
                s.meta.import_tr.cancel_open()
            }
        };
        for e in open {
            self.chat_emit(sid, e.body, e.agent_path, 0).await;
        }
        self.chat_emit(
            sid,
            ChatBody::TurnDone {
                status: status.into(),
                error: (status == "failed").then(|| "The turn in the terminal did not finish.".to_string()),
                usage: None,
            },
            None,
            0,
        )
        .await;
        if let Some(s) = self.chats.sessions.get_mut(sid) {
            s.meta.turn = None;
            s.meta.import_tr = claude::TState::default();
            s.meta.last_at = iso_now();
        }
    }

    /// The turn of `pane` a chat was showing ended there (`failed`: it did not finish): the chat
    /// shows the rest of it, takes the session (the pane closes) and sends what waited.
    pub(crate) async fn chat_pane_turn_over(&mut self, pane: &str, failed: bool) {
        let Some(sid) = self
            .chats
            .sessions
            .values()
            .find(|s| s.meta.handoff_from.as_deref() == Some(pane))
            .map(|s| s.meta.id.clone())
        else {
            return;
        };
        self.chat_import(&sid, Some(if failed { "failed" } else { "completed" }))
            .await;
        if let Some(s) = self.chats.sessions.get_mut(&sid) {
            s.meta.handoff_from = None;
            s.meta.status = "parked".into();
        }
        self.chat_close_pane(pane).await;
        crate::log!("chat {sid}: the turn in {pane} ended; the chat has the session");
        let next = self.chats.sessions.get_mut(&sid).and_then(|s| s.queue.pop_front());
        if let Some(text) = next {
            match self.chat_spawn(&sid).await {
                Ok(()) => self.chat_deliver(&sid, &text).await,
                Err(e) => self.chat_notice(&sid, &e.code, e.message).await,
            }
        }
        self.chat_save(&sid);
        self.chat_offers_changed().await;
    }

    // ── a chat follows its agent session through panes (design §5.1) ──────
    //
    // The pane's hooks say which agent session runs there (`session.started`
    // with the session id and its source, `session.ended`). With that:
    //  - a chat bound to a pane is released when its session ends there (the
    //    agent exited, or a new session started in its place): the chat can
    //    drive it again;
    //  - a session that a chat holds, started in a pane (`--resume <id>`, or
    //    `--continue` landing on it), binds that chat to the pane: its history
    //    stays, "Back to chat" works once the agent is idle. If the chat was
    //    driving it (its child alive), that is two writers on one session: the
    //    chat pauses (its turn stops) and says so; the terminal carries on;
    //  - every pane's agent says whether it can open as a chat, and which chat
    //    holds its session (`Agent.chat`), so web, the app and the TUI can
    //    offer "Open as chat" again whenever an agent (re)starts in a pane.
    // Plugin-generic: any plugin whose hooks map `session.started` with the
    // session id (and whose manifest has `[chat]`) gets it.

    /// The chat that holds `vendor` (an agent session id of `plugin`), if any.
    fn chat_by_vendor(&self, plugin: &str, vendor: &str) -> Option<String> {
        self.chats
            .sessions
            .values()
            .filter(|s| s.meta.plugin == plugin && s.meta.vendor_session == vendor && s.meta.status != "closed")
            .max_by(|a, b| a.meta.last_at.cmp(&b.meta.last_at))
            .map(|s| s.meta.id.clone())
    }

    /// `Agent.chat` for a pane's agent of `kind` on agent session `vendor`.
    pub(crate) fn chat_offer(&self, kind: &str, vendor: Option<&str>) -> Option<tmuxedo_protocol::frames::AgentChat> {
        let vendor = vendor.filter(|v| !v.is_empty())?;
        let plugin = self.plugins.by_label(kind)?;
        let plugin = self.chat_plugin(plugin.id()).ok()?;
        if let Some(id) = self.chat_by_vendor(plugin.id(), vendor) {
            return Some(tmuxedo_protocol::frames::AgentChat { id: Some(id) });
        }
        self.chat_agent_ok(plugin.as_ref()).ok()?;
        let env = self.chat_env("x", plugin.as_ref(), None);
        let login = self.chat_login(plugin.as_ref(), &env);
        self.chat_login_allowed(plugin.as_ref(), &login).ok()?;
        Some(tmuxedo_protocol::frames::AgentChat { id: None })
    }

    /// Chats changed (one bound, released, started or closed; the policy):
    /// every pane's `Agent.chat` is worked out again (a status frame where it changed).
    pub(crate) async fn chat_offers_changed(&mut self) {
        let panes: Vec<String> = self
            .state
            .panes
            .iter()
            .filter(|p| p.pane.agent.is_some())
            .map(|p| p.pane.id.clone())
            .collect();
        for p in panes {
            self.agent_update(&p, false).await;
        }
    }

    /// The pane `sid` continued in no longer runs its session: the chat drives it again.
    async fn chat_release(&mut self, sid: &str, code: &str, why: &str) {
        let pane = {
            let Some(s) = self.chats.sessions.get_mut(sid) else {
                return;
            };
            if s.meta.status != "terminal" {
                return;
            }
            s.meta.status = "parked".into();
            s.meta.pane_id.take()
        };
        let known = !self.chats.sessions[sid].meta.transcript.is_empty();
        crate::log!("chat {sid}: released from {} ({code})", pane.as_deref().unwrap_or("?"));
        self.chat_emit(
            sid,
            ChatBody::SessionHandoff {
                to: "chat".into(),
                pane_id: pane,
            },
            None,
            0,
        )
        .await;
        if known {
            // The turns taken there are shown from the agent's transcript.
            self.chat_import(sid, Some("completed")).await;
            self.chat_notice(sid, code, format!("{why} You can carry on here."))
                .await;
        } else {
            self.chat_notice(
                sid,
                code,
                format!("{why} You can carry on here: the agent remembers the conversation, turns taken in the terminal included."),
            )
            .await;
        }
        self.chat_save(sid);
        self.chat_offers_changed().await;
    }

    /// `session.started` in a pane (plugin `plugin_id`, agent session `vendor`, `source` as the agent says).
    pub(crate) async fn chat_pane_started(&mut self, pane: &str, plugin_id: &str, vendor: &str, source: Option<&str>) {
        // A chat bound to this pane on another session: that session ended here.
        let replaced: Vec<String> = self
            .chats
            .sessions
            .values()
            .filter(|s| s.meta.status == "terminal" && s.meta.pane_id.as_deref() == Some(pane))
            .filter(|s| s.meta.vendor_session != vendor)
            .map(|s| s.meta.id.clone())
            .collect();
        for sid in replaced {
            self.chat_release(
                &sid,
                "terminal_new_session",
                "A new conversation started in the terminal.",
            )
            .await;
        }
        let Some(sid) = self.chat_by_vendor(plugin_id, vendor) else {
            return self.chat_offers_changed().await;
        };
        let (bound, alive, working) = {
            let s = &self.chats.sessions[&sid];
            (
                s.meta.status == "terminal" && s.meta.pane_id.as_deref() == Some(pane),
                s.alive,
                s.meta.turn.is_some(),
            )
        };
        if bound {
            // The pane a handoff opened (or the same pane again): nothing changes.
            return self.chat_offers_changed().await;
        }
        crate::log!(
            "chat {sid}: its session started in {pane} (source {}){}",
            source.unwrap_or("?"),
            if alive { "; the chat was driving it: paused" } else { "" }
        );
        // What the chat showed so far is read; the terminal's turns are the lines after.
        self.chat_transcript_mark(&sid);
        let dropped = {
            let s = self.chats.sessions.get_mut(&sid).expect("found");
            s.meta.status = "terminal".into();
            s.meta.pane_id = Some(pane.to_string());
            if alive && working {
                s.meta.tr.interrupting = true;
            }
            std::mem::take(&mut s.queue).len()
        };
        if alive {
            // Two writers on one session (design §10.7): the terminal has it now; the chat's agent stops.
            let pending = {
                let s = self.chats.sessions.get_mut(&sid).expect("found");
                if s.stopping == Some(Stop::Handoff) {
                    s.stopping = None;
                    s.pending.take()
                } else {
                    None
                }
            };
            if let Some(reply) = pending {
                // A "to terminal" handoff was waiting for the agent: it is in this pane now.
                let info = self.chats.sessions[&sid].info();
                respond(
                    reply,
                    Ok(json!({ "type": "chat_handoff", "paneId": pane, "session": info })),
                    self,
                );
            }
            self.chat_stop(&sid, Stop::Park);
        }
        self.chat_emit(
            &sid,
            ChatBody::SessionHandoff {
                to: "terminal".into(),
                pane_id: Some(pane.to_string()),
            },
            None,
            0,
        )
        .await;
        if alive {
            let mut t = String::from(
                "This conversation was opened in a terminal, so the chat paused: one place drives it at a time. \
                 It continues there; use Back to chat when the agent is idle.",
            );
            if dropped > 0 {
                t.push_str(&format!(
                    " {dropped} waiting message{} not sent.",
                    if dropped == 1 { " was" } else { "s were" }
                ));
            }
            self.chat_notice(&sid, "opened_elsewhere", t).await;
        }
        self.chat_save(&sid);
        self.chat_offers_changed().await;
    }

    /// `session.ended` in a pane: a chat bound to it (on that session) is released.
    pub(crate) async fn chat_pane_ended(&mut self, pane: &str, vendor: Option<&str>) {
        // A turn the chat was showing ended with the agent: the chat has the session now.
        self.chat_pane_turn_over(pane, true).await;
        let bound: Vec<String> = self
            .chats
            .sessions
            .values()
            .filter(|s| s.meta.status == "terminal" && s.meta.pane_id.as_deref() == Some(pane))
            .filter(|s| vendor.is_none_or(|v| s.meta.vendor_session == v))
            .map(|s| s.meta.id.clone())
            .collect();
        for sid in bound {
            self.chat_release(&sid, "terminal_ended", "The agent in the terminal stopped.")
                .await;
        }
    }
}

/// Whether an agent CLI of version `have` is older than the `min` its chat mode needs.
pub(crate) fn agent_too_old(have: Option<&str>, min: &str) -> bool {
    !min.is_empty() && have.is_some_and(|v| !crate::skill::version_at_least(Some(v), min))
}

/// The longest model name a chat may ask for.
pub const MAX_MODEL: usize = 100;

/// A model name the CLI is given as one argument: letters, digits and `._:/@[]-`,
/// never starting with `-` (it would read as a flag). Aliases (`sonnet`,
/// `opus[1m]`) and full names (`claude-opus-5-5`, `us.anthropic.…`) pass.
pub fn valid_model(m: &str) -> bool {
    !m.is_empty()
        && m.len() <= MAX_MODEL
        && !m.starts_with('-')
        && m.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "._:/@[]-".contains(ch))
}

/// `model` from a `chat.start` / `chat.model`: absent or empty is None; a bad
/// name is `invalid_model`; a plugin with no `model_flag` is `model_unsupported`.
fn chat_model_param(p: &Value, c: &ChatSection, name: &str) -> Result<Option<String>, ApiErr> {
    let Some(m) = str_param(p, "model").map(str::trim).filter(|m| !m.is_empty()) else {
        return Ok(None);
    };
    if !valid_model(m) {
        return Err(err(
            "invalid_model",
            format!(
                "{} is not a model name (letters, digits and ._:/@[]-, at most {MAX_MODEL})",
                claude::cut(m, 40)
            ),
        ));
    }
    if c.model_flag.is_empty() {
        return Err(err(
            "model_unsupported",
            format!("{name} chats run on the CLI's default model"),
        ));
    }
    Ok(Some(m.to_string()))
}

fn check_text(t: &str) -> Result<(), ApiErr> {
    if t.trim().is_empty() {
        return Err(err("invalid_params", "text is empty"));
    }
    if t.len() > MAX_SEND_BYTES {
        return Err(err(
            "too_large",
            format!("a message is at most {MAX_SEND_BYTES} bytes; attach a file instead"),
        ));
    }
    Ok(())
}

/// How many hook-shape lines one runner process writes (see [`log_hook_shape`]).
const HOOK_SHAPE_LINES: u32 = 40;
static HOOK_SHAPES_LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// What a chat child's permission hook carries, by NAME only: the payload's
/// top-level keys, the keys of `tool_input`, and whether `tool_use_id` is
/// there. Never a value: a command or a file's text can hold a secret.
/// It answers, from a real CLI, whether a decision can be tied to its call by
/// id (docs/handoff/chat-tools.md, "the toolId finding").
fn hook_shape(native: &Value) -> Option<String> {
    let event = native["hook_event_name"].as_str().unwrap_or("");
    if event != "PermissionRequest" && event != "PreToolUse" {
        return None;
    }
    let names = |v: Option<&Value>| -> String {
        let mut k: Vec<&str> = v
            .and_then(Value::as_object)
            .map(|o| o.keys().map(String::as_str).collect())
            .unwrap_or_default();
        k.sort_unstable();
        k.join(",")
    };
    let has_id = native["tool_use_id"].as_str().is_some_and(|i| !i.is_empty());
    let tool: String = native["tool_name"]
        .as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    Some(format!(
        "chat hook shape: event={event} tool={tool} tool_use_id={} keys=[{}] input_keys=[{}]",
        if has_id { "yes" } else { "no" },
        names(Some(native)),
        names(native.get("tool_input")),
    ))
}

/// The first [`HOOK_SHAPE_LINES`] permission hooks of a runner process, logged by shape.
fn log_hook_shape(native: &Value, guard: bool) {
    use std::sync::atomic::Ordering;
    let Some(line) = hook_shape(native) else { return };
    if HOOK_SHAPES_LOGGED.fetch_add(1, Ordering::Relaxed) < HOOK_SHAPE_LINES {
        crate::log!("{line} guard={guard}");
    }
}

/// The complete lines in `buf` (each with its newline), leaving the unfinished rest. The first
/// `old` bytes were there before the last read and hold no newline: they are not searched again,
/// so a long line arriving in many reads costs its length once (not once per read), and the
/// rest is moved once per read (not once per line).
fn take_lines(buf: &mut Vec<u8>, old: usize) -> Vec<Vec<u8>> {
    let mut lines = vec![];
    let (mut start, mut from) = (0, old.min(buf.len()));
    while let Some(i) = buf[from..].iter().position(|b| *b == b'\n') {
        from += i + 1;
        lines.push(buf[start..from].to_vec());
        start = from;
    }
    buf.drain(..start);
    lines
}

#[cfg(test)]
mod hook_shape_tests {
    use super::hook_shape;
    use serde_json::json;

    #[test]
    fn names_only_never_a_value() {
        let line = hook_shape(&json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash",
            "tool_use_id": "toolu_1",
            "session_id": "s-secret",
            "tool_input": {"command": "deploy --token SECRET-VALUE x", "description": "d"},
        }))
        .unwrap();
        assert_eq!(
            line,
            "chat hook shape: event=PermissionRequest tool=Bash tool_use_id=yes \
             keys=[hook_event_name,session_id,tool_input,tool_name,tool_use_id] input_keys=[command,description]"
        );
        assert!(!line.contains("SECRET") && !line.contains("toolu_1") && !line.contains("s-secret"));
    }

    #[test]
    fn no_id_other_events_and_odd_names() {
        let line =
            hook_shape(&json!({"hook_event_name":"PreToolUse","tool_name":"mcp__x y;rm","tool_input":"text"})).unwrap();
        assert!(
            line.contains("tool=mcp__xyrm tool_use_id=no ") && line.ends_with("input_keys=[]"),
            "{line}"
        );
        assert!(hook_shape(&json!({"hook_event_name":"Stop","tool_name":"Bash"})).is_none());
        assert!(hook_shape(&json!("junk")).is_none());
    }
}

#[cfg(test)]
mod take_lines_tests {
    use super::take_lines;

    /// Feed `data` in `step`-byte reads, as `chat_data` does.
    fn feed(data: &[u8], step: usize) -> (Vec<Vec<u8>>, Vec<u8>) {
        let (mut buf, mut all) = (vec![], vec![]);
        for chunk in data.chunks(step) {
            let old = buf.len();
            buf.extend_from_slice(chunk);
            all.extend(take_lines(&mut buf, old));
        }
        (all, buf)
    }

    #[test]
    fn lines_split_across_reads_and_many_in_one_read() {
        let data = b"one\ntwo\n\nthree is longer\nrest";
        for step in [1, 2, 3, 5, 7, 64] {
            let (lines, rest) = feed(data, step);
            assert_eq!(
                lines,
                [&b"one\n"[..], b"two\n", b"\n", b"three is longer\n"],
                "step {step}"
            );
            assert_eq!(rest, b"rest", "step {step}");
        }
    }

    #[test]
    fn a_long_line_in_many_reads_then_a_short_one() {
        let mut data = vec![b'x'; 5 * 1024 * 1024];
        data.extend_from_slice(b"\n{\"after\":1}\n");
        let (lines, rest) = feed(&data, 64 * 1024);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), 5 * 1024 * 1024 + 1);
        assert_eq!(lines[1], b"{\"after\":1}\n");
        assert!(rest.is_empty());
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    #[test]
    fn resource_attributes_leave_the_shared_settings_file() {
        let mut doc = json!({ "env": { "OTEL_RESOURCE_ATTRIBUTES": "team=x", "A": "1" } });
        assert_eq!(take_settings_resource_attrs(&mut doc).as_deref(), Some("team=x"));
        assert_eq!(doc, json!({ "env": { "A": "1" } }));
        assert_eq!(take_settings_resource_attrs(&mut json!({ "hooks": {} })), None);
    }
}
