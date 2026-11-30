//! Background sessions outside tmuxedo's panes (PLAN Phase 18, D-18;
//! docs/design/multi-agent-workflows.md §4.3).
//!
//! Some agent CLIs keep sessions of their own running outside any terminal
//! (Claude Code's `claude --bg`, listed by `claude agents --json`). They are
//! invisible to the runner's PTYs, so they are surfaced instead:
//!
//! - **`agent.background {}`** asks every enabled plugin whose
//!   `[multi_agent] background_list` names a command (the plugin's own CLI,
//!   no shell) and answers the sessions it prints. Nothing polls on its own:
//!   a client asks while someone is looking (web: every 30 s while the
//!   dashboard is visible), so a machine nobody watches runs nothing.
//! - **`agent.background_open {plugin, id}`** opens one of those sessions in
//!   a new tab with the plugin's `attach_argv` (Claude: `claude attach <id>`),
//!   after which it is a pane like any other. Only an id the last listing
//!   returned is accepted; the second open of the same session focuses the
//!   pane already showing it.
//!
//! The commands come from the manifest the runner holds; a caller names a
//! plugin and a session id, never argv.

use crate::api::{err, respond, ApiResult, ReplyTo};
use crate::daemon::{Daemon, Internal};
use crate::events::Event;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// The methods, routed in `api.rs` `request()`.
pub const METHODS: &[&str] = &["agent.background", "agent.background_open"];

/// How long one plugin's list command may take.
pub const LIST_LIMIT: Duration = Duration::from_secs(10);
/// Sessions kept per plugin.
pub const MAX_SESSIONS: usize = 50;
/// Bytes of a list command's output read.
const MAX_OUTPUT: usize = 512 * 1024;

/// What the runner remembers between a listing and an open.
#[derive(Debug, Default)]
pub struct Background {
    /// The last listing per plugin (cleaned entries).
    last: BTreeMap<String, Vec<Value>>,
    /// `(plugin, id)` → the pane it was opened in.
    opened: BTreeMap<(String, String), String>,
}

/// A session id goes into argv: letters, digits and `._:-`, 1 to 128 of them.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
}

fn short(v: &Value, max: usize) -> Option<String> {
    v.as_str()
        .map(|s| s.chars().filter(|c| !c.is_control()).take(max).collect::<String>())
        .filter(|s| !s.is_empty())
}

/// The sessions in a list command's output: a JSON array (or `{sessions}` /
/// `{agents}`) of objects with at least an `id`. Only background sessions
/// are kept (an entry whose `kind` is something else, such as an
/// interactive session in a terminal, is left out); unknown fields are
/// dropped, strings are cut short. `None` when the output is not JSON.
pub fn parse_list(stdout: &str) -> Option<Vec<Value>> {
    let v: Value = serde_json::from_str(stdout.trim()).ok()?;
    let items = match &v {
        Value::Array(a) => a.clone(),
        Value::Object(o) => o
            .get("sessions")
            .or_else(|| o.get("agents"))
            .and_then(Value::as_array)
            .cloned()?,
        _ => return None,
    };
    let mut out = vec![];
    for it in items {
        let Some(id) = it.get("id").and_then(Value::as_str).filter(|i| valid_id(i)) else {
            continue;
        };
        if it
            .get("kind")
            .and_then(Value::as_str)
            .is_some_and(|k| k != "background")
        {
            continue;
        }
        let mut e = Map::new();
        e.insert("id".into(), json!(id));
        if let Some(n) = short(&it["name"], 120) {
            e.insert("name".into(), json!(n));
        }
        if let Some(c) = short(&it["cwd"], 1024) {
            e.insert("cwd".into(), json!(c));
        }
        let state = it.get("state").or_else(|| it.get("status"));
        if let Some(s) = state.and_then(|s| short(s, 32)) {
            if s.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                e.insert("state".into(), json!(s));
            }
        }
        if let Some(t) = it.get("startedAt").and_then(Value::as_u64) {
            e.insert("startedAt".into(), json!(t));
        }
        out.push(Value::Object(e));
        if out.len() >= MAX_SESSIONS {
            break;
        }
    }
    Some(out)
}

/// Run one list command (no shell, the plugin's scrubbed env) and parse it.
async fn run_list(argv: Vec<String>, scrub: Vec<String>) -> Result<Vec<Value>, String> {
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    for k in scrub {
        cmd.env_remove(k);
    }
    match tokio::time::timeout(LIST_LIMIT, cmd.output()).await {
        Err(_) => Err("timeout".into()),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Err("not_installed".into()),
        Ok(Err(_)) => Err("failed".into()),
        Ok(Ok(o)) if !o.status.success() => Err("failed".into()),
        Ok(Ok(o)) => {
            let out = &o.stdout[..o.stdout.len().min(MAX_OUTPUT)];
            parse_list(&String::from_utf8_lossy(out)).ok_or_else(|| "unreadable".to_string())
        }
    }
}

impl Daemon {
    /// The program behind a plugin's CLI: a test's fake, else its first
    /// `agent.binaries` found on the runner's PATH (never the pane's shim).
    fn background_program(&self, plugin: &str) -> Option<PathBuf> {
        if let Some(p) = self.opts.agent_cli.get(plugin) {
            return Some(p.clone());
        }
        let p = self.plugins.get(plugin)?;
        let name = p.manifest().agent.binaries.first()?.clone();
        self.background_lookup(&name).ok()
    }

    /// The real `name` (crate::agent_path): PATH, login shell, install folders.
    fn background_lookup(&self, name: &str) -> Result<PathBuf, crate::agent_path::NotFound> {
        crate::agent_path::find(name, self.shim_dir.as_deref())
    }

    pub(crate) async fn background_request(&mut self, method: &str, p: &Value, reply: ReplyTo) {
        match method {
            "agent.background" => self.background_list(reply),
            _ => {
                let r = self.background_open(p).await;
                respond(reply, r, self)
            }
        }
    }

    fn background_list(&mut self, reply: ReplyTo) {
        let mut jobs = vec![];
        for id in self.plugins.ids() {
            if !self.plugins.enabled(id) {
                continue;
            }
            let Some(plugin) = self.plugins.get(id) else { continue };
            let Some(ma) = plugin.manifest().multi_agent.clone() else {
                continue;
            };
            if ma.background_list.is_empty() {
                continue;
            }
            let scrub: Vec<String> = std::env::vars_os()
                .filter_map(|(k, _)| k.into_string().ok())
                .filter(|k| plugin.scrubs(k))
                .collect();
            jobs.push((id.to_string(), ma.background_list.clone(), scrub));
        }
        let programs: Vec<Option<PathBuf>> = jobs.iter().map(|(id, _, _)| self.background_program(id)).collect();
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let mut found = vec![];
            for ((id, args, scrub), prog) in jobs.into_iter().zip(programs) {
                let r = match prog {
                    None => Err("not_installed".to_string()),
                    Some(prog) => {
                        let mut argv = vec![prog.to_string_lossy().into_owned()];
                        argv.extend(args);
                        run_list(argv, scrub).await
                    }
                };
                found.push((id, r));
            }
            let _ = tx.send(Internal::Background { reply, found });
        });
    }

    /// The list commands answered: remember, mark what is open in a pane, answer.
    pub(crate) fn background_listed(&mut self, reply: ReplyTo, found: Vec<(String, Result<Vec<Value>, String>)>) {
        self.background.opened.retain(|_, pane| self.state.pane(pane).is_some());
        let mut sessions = vec![];
        let mut errors = vec![];
        for (plugin, r) in found {
            match r {
                Ok(list) => {
                    for s in &list {
                        let mut s = s.clone();
                        s["plugin"] = json!(plugin);
                        let key = (plugin.clone(), s["id"].as_str().unwrap_or_default().to_string());
                        if let Some(pane) = self.background.opened.get(&key) {
                            s["paneId"] = json!(pane);
                        }
                        sessions.push(s);
                    }
                    self.background.last.insert(plugin, list);
                }
                Err(e) => {
                    // A CLI that is not installed is not a problem to report.
                    if e != "not_installed" {
                        errors.push(json!({ "plugin": plugin, "error": e }));
                    }
                    self.background.last.remove(&plugin);
                }
            }
        }
        let mut out = json!({ "type": "background_sessions", "sessions": sessions });
        if !errors.is_empty() {
            out["errors"] = json!(errors);
        }
        respond(reply, Ok(out), self)
    }

    async fn background_open(&mut self, p: &Value) -> ApiResult {
        let s = |k: &str| p.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
        let plugin = s("plugin")
            .ok_or_else(|| err("invalid_params", "plugin is required"))?
            .to_string();
        let id = s("id")
            .ok_or_else(|| err("invalid_params", "id is required"))?
            .to_string();
        if !valid_id(&id) {
            return Err(err("invalid_params", "id is not a session id"));
        }
        let Some(pl) = self.plugins.get(&plugin) else {
            return Err(err("plugin_not_found", format!("no plugin {plugin}")));
        };
        if !self.plugins.enabled(&plugin) {
            return Err(err("plugin_disabled", format!("plugin {plugin} is disabled")));
        }
        let attach = pl
            .manifest()
            .multi_agent
            .as_ref()
            .map(|m| m.attach_argv.clone())
            .unwrap_or_default();
        if attach.is_empty() {
            return Err(err(
                "not_supported",
                format!("{plugin} cannot open a background session in a pane"),
            ));
        }
        let Some(entry) = self
            .background
            .last
            .get(&plugin)
            .and_then(|l| l.iter().find(|e| e["id"] == id.as_str()))
            .cloned()
        else {
            return Err(err(
                "session_not_found",
                format!("no background session {id}; list them again"),
            ));
        };
        let key = (plugin.clone(), id.clone());
        if let Some(pane) = self.background.opened.get(&key).cloned() {
            if self.state.pane(&pane).is_some() {
                let _ = self.state.focus_pane(&pane);
                self.commit_topology().await;
                return Ok(json!({ "type": "background_opened", "pane_id": pane, "existing": true }));
            }
        }
        let prog = match self.opts.agent_cli.get(&plugin) {
            Some(p) => p.clone(),
            None => {
                let p = self.plugins.get(&plugin);
                let name = p.as_ref().and_then(|p| p.manifest().agent.binaries.first().cloned());
                let label = p.map(|p| p.manifest().name.clone()).unwrap_or_else(|| plugin.clone());
                let name =
                    name.ok_or_else(|| err("not_installed", format!("{label} is not installed on this machine")))?;
                self.background_lookup(&name)
                    .map_err(|e| err("not_installed", e.message(&label)))?
            }
        };
        let mut argv = vec![prog.to_string_lossy().into_owned()];
        argv.extend(attach.iter().map(|a| a.replace("{id}", &id)));
        let cwd = entry["cwd"]
            .as_str()
            .filter(|c| std::path::Path::new(c).is_dir())
            .map(str::to_owned);
        let label = entry["name"].as_str().unwrap_or(&id).to_string();
        // The session gets a pane of ours: it meets the machine's session limit, and its
        // slot is held (moved to the pane) until the attached agent shows there.
        let held = format!("background:{plugin}:{id}");
        self.session_gate(&held)?;
        let (tab, pane) = match self.open_in_new_tab(s("workspace_id"), cwd, &label, &argv).await {
            Ok(x) => x,
            Err(e) => {
                self.session_release(&held);
                return Err(err("internal", e));
            }
        };
        self.session_limits.rekey(&held, &crate::session_limit::pane_key(&pane));
        if let Some(rec) = self.state.pane_mut(&pane) {
            rec.meta.kind = Some(plugin.clone());
        }
        self.background.opened.insert(key, pane.clone());
        self.persist();
        Ok(json!({ "type": "background_opened", "pane_id": pane, "tab_id": tab, "existing": false }))
    }

    /// A new tab (in `ws`, else the focused workspace) running `argv`, then
    /// a login shell. Answers `(tab, pane)`.
    pub(crate) async fn open_in_new_tab(
        &mut self,
        ws: Option<&str>,
        cwd: Option<String>,
        label: &str,
        argv: &[String],
    ) -> Result<(String, String), String> {
        let ws = match ws {
            Some(w) if self.state.workspace(w).is_some() => w.to_string(),
            Some(w) => return Err(format!("no workspace {w}")),
            None => self
                .state
                .focused_workspace()
                .map(|w| w.id.clone())
                .ok_or("no workspace")?,
        };
        let cwd = match cwd {
            Some(c) => c,
            None => self.new_pane_cwd(self.state.workspace(&ws).map(|w| w.cwd.clone())),
        };
        let cmd = argv
            .iter()
            .map(|a| crate::plugin::sh_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let run = crate::plugin::run_then_shell(&self.shell, &cmd);
        let default = self.default_argv();
        let (tab, pane) = self
            .state
            .create_tab(
                &ws,
                &cwd,
                Some(label.chars().take(40).collect()),
                default,
                Default::default(),
            )
            .map_err(|e| e.1)?;
        let _ = self.state.focus_pane(&pane);
        self.spawn_pane(&pane, Some(run));
        self.emit(Event::new("tab_created", json!({ "tab": self.tab_info(&tab) })));
        self.emit(Event::new("pane_created", json!({ "pane": self.pane_info(&pane) })));
        self.commit_topology().await;
        Ok((tab, pane))
    }
}
