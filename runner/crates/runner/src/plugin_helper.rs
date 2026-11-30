//! A plugin's helper process, as far as widgets need it (docs/design/plugins.md
//! §6, docs/design/widgets.md §7, docs/protocol.md "Plugin widgets"): the data
//! of a `[[widget]]` with `data = "custom"` comes from the plugin's helper in
//! `widget_data` frames.
//!
//! - **Which plugins.** Only a local (dev) plugin may have a helper (D-2: curated
//!   plugins stay manifest-only until helpers are sandboxed; built-ins need
//!   none). The executable is `<plugin root>/helper/<os>-<arch>`.
//! - **When.** Started lazily, once per machine and plugin, the first time a
//!   custom widget of that plugin is read (`plugin.widget_read`); nobody looking
//!   at one means no process. Stopped when the plugin is disabled.
//! - **The wire.** NDJSON on stdio, `{id?, method, params}`. Host → helper:
//!   `init {contract, plugin, widgets}` and `shutdown`. Helper → host:
//!   `widget_data {widget, data}`; anything else is ignored. The helper gets a
//!   clean environment (no runner socket, no secrets) and its own folder as cwd.
//! - **Limits.** A line over [`MAX_LINE`] bytes, a widget the manifest does not
//!   declare as `custom`, or `data` that is not a JSON object is dropped. Only
//!   the newest frame per widget is kept. A crash restarts it after a backoff;
//!   three crashes in five minutes stop it for this machine until the plugin is
//!   enabled again (`state: failed`).

use crate::plugin::manifest::WidgetDecl;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// The channel a helper feeds.
pub const CUSTOM: &str = "custom";
/// The helper contract this host speaks.
pub const CONTRACT: &str = "1";
/// The longest `widget_data` line kept (bytes).
pub const MAX_LINE: usize = 64 * 1024;
/// Crashes within [`CRASH_WINDOW`] that stop the helper.
pub const MAX_CRASHES: usize = 3;
pub const CRASH_WINDOW: Duration = Duration::from_secs(300);

/// The helper executable for this OS and CPU, under a plugin's root.
pub fn helper_path(root: &Path) -> PathBuf {
    root.join("helper")
        .join(format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH))
}

/// The newest data of one custom widget.
#[derive(Debug, Clone, PartialEq)]
pub struct Latest {
    pub data: Value,
    pub at_ms: u64,
}

#[derive(Default)]
struct Shared {
    latest: HashMap<String, Latest>,
    /// `starting` | `running` | `restarting` | `failed`
    state: &'static str,
    reason: Option<String>,
    stop: bool,
}

struct Running {
    shared: Arc<Mutex<Shared>>,
}

/// Every running helper, by plugin id.
#[derive(Default)]
pub struct Helpers {
    running: BTreeMap<String, Running>,
}

/// One `widget_data` frame, checked against the plugin's declarations:
/// `Some((widget, data))` when it is kept.
pub fn accept_frame(line: &str, decls: &[WidgetDecl]) -> Option<(String, Value)> {
    if line.len() > MAX_LINE {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    if v["method"].as_str() != Some("widget_data") {
        return None;
    }
    let widget = v["params"]["widget"].as_str()?;
    let data = &v["params"]["data"];
    let declared = decls.iter().any(|d| d.name == widget && d.data == CUSTOM);
    (declared && data.is_object()).then(|| (widget.to_string(), data.clone()))
}

impl Helpers {
    /// The custom widget's newest data and the helper's state, starting the
    /// helper when it is not running. `Err` = this plugin has no helper here.
    pub fn read(
        &mut self,
        plugin: &str,
        root: &Path,
        tier: &str,
        decls: &[WidgetDecl],
        widget: &str,
    ) -> Result<Value, String> {
        if tier != "local" {
            return Err(format!(
                "{plugin} is a {tier} plugin; only a local plugin may run a helper"
            ));
        }
        let exe = helper_path(root);
        if !exe.is_file() {
            return Err(format!("{plugin} has no helper for this machine ({})", exe.display()));
        }
        let shared = match self.running.get(plugin) {
            Some(r) => r.shared.clone(),
            None => {
                let shared = Arc::new(Mutex::new(Shared {
                    state: "starting",
                    ..Default::default()
                }));
                let names: Vec<String> = decls
                    .iter()
                    .filter(|d| d.data == CUSTOM)
                    .map(|d| d.name.clone())
                    .collect();
                tokio::spawn(supervise(
                    exe,
                    root.to_path_buf(),
                    plugin.to_string(),
                    decls.to_vec(),
                    names,
                    shared.clone(),
                ));
                self.running
                    .insert(plugin.to_string(), Running { shared: shared.clone() });
                shared
            }
        };
        let s = shared.lock().unwrap_or_else(|e| e.into_inner());
        let l = s.latest.get(widget);
        Ok(json!({
            "type": "widget_data",
            "plugin_id": plugin,
            "widget": widget,
            "helper": s.state,
            "reason": s.reason,
            "data": l.map(|l| l.data.clone()),
            "at_unix_ms": l.map(|l| l.at_ms),
        }))
    }

    /// Stop a plugin's helper (it was disabled); the next read starts it afresh.
    pub fn stop(&mut self, plugin: &str) {
        if let Some(r) = self.running.remove(plugin) {
            r.shared.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        }
    }
}

impl Drop for Helpers {
    fn drop(&mut self) {
        for r in self.running.values() {
            r.shared.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        }
    }
}

fn set(shared: &Mutex<Shared>, state: &'static str, reason: Option<String>) {
    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
    s.state = state;
    s.reason = reason;
}

fn stopped(shared: &Mutex<Shared>) -> bool {
    shared.lock().unwrap_or_else(|e| e.into_inner()).stop
}

/// Run the helper, restarting it after a crash, until it is stopped or has
/// crashed [`MAX_CRASHES`] times within [`CRASH_WINDOW`].
async fn supervise(
    exe: PathBuf,
    root: PathBuf,
    plugin: String,
    decls: Vec<WidgetDecl>,
    names: Vec<String>,
    shared: Arc<Mutex<Shared>>,
) {
    let mut crashes: Vec<Instant> = vec![];
    let mut backoff = Duration::from_millis(500);
    loop {
        if stopped(&shared) {
            return;
        }
        let why = run_once(&exe, &root, &plugin, &decls, &names, &shared).await;
        if stopped(&shared) {
            return;
        }
        let now = Instant::now();
        crashes.retain(|t| now.duration_since(*t) < CRASH_WINDOW);
        crashes.push(now);
        crate::log!("plugin {plugin}: helper stopped ({why})");
        if crashes.len() >= MAX_CRASHES {
            set(
                &shared,
                "failed",
                Some(format!("the helper stopped {MAX_CRASHES} times in five minutes: {why}")),
            );
            return;
        }
        set(&shared, "restarting", Some(why));
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn run_once(
    exe: &Path,
    root: &Path,
    plugin: &str,
    decls: &[WidgetDecl],
    names: &[String],
    shared: &Mutex<Shared>,
) -> String {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("--contract")
        .arg(CONTRACT)
        .current_dir(root)
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("TMUXEDO_PLUGIN_ID", plugin)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    for k in ["HOME", "LANG", "LC_ALL", "TZ"] {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return format!("could not start: {e}"),
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return "no stdio".into();
    };
    let init =
        json!({ "id": 1, "method": "init", "params": { "contract": CONTRACT, "plugin": plugin, "widgets": names } });
    let _ = stdin.write_all(format!("{init}\n").as_bytes()).await;
    set(shared, "running", None);
    let mut lines = BufReader::new(stdout);
    let mut buf = Vec::new();
    let why = loop {
        // A bounded read: a line longer than MAX_LINE is read through and dropped. A
        // read cut short by the stop check keeps what it read in `buf` (cleared per line).
        let r = tokio::select! {
            r = read_line_bounded(&mut lines, &mut buf) => r,
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                if stopped(shared) {
                    let _ = stdin.write_all(b"{\"method\":\"shutdown\"}\n").await;
                    let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
                    return "stopped".into();
                }
                continue;
            }
        };
        match r {
            Ok(0) => break "it exited".to_string(),
            Ok(_) => {
                let line = std::str::from_utf8(&buf).map(|l| l.trim_end().to_string());
                buf.clear();
                let Ok(line) = line else { continue };
                if let Some((w, data)) = accept_frame(&line, decls) {
                    let at_ms = crate::util::now_ms();
                    shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .latest
                        .insert(w, Latest { data, at_ms });
                }
            }
            Err(e) => break e.to_string(),
        }
    };
    let status = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
    match status {
        Ok(Ok(s)) => format!("{why}, {s}"),
        _ => why,
    }
}

/// Read one line into `buf`, keeping at most `MAX_LINE + 1` bytes of it.
/// Returns the bytes consumed (0 at the end).
async fn read_line_bounded<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R, buf: &mut Vec<u8>) -> std::io::Result<usize> {
    let mut total = 0;
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(total);
        }
        let (n, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        let room = (MAX_LINE + 1).saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..n.min(room)]);
        r.consume(n);
        total += n;
        if done {
            return Ok(total);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decls() -> Vec<WidgetDecl> {
        let custom = WidgetDecl {
            name: "queue".into(),
            title: "Queue".into(),
            data: CUSTOM.into(),
            ..Default::default()
        };
        let usage = WidgetDecl {
            name: "limits".into(),
            title: "Limits".into(),
            data: "usage".into(),
            ..Default::default()
        };
        vec![custom, usage]
    }

    #[test]
    fn only_a_declared_custom_widget_with_an_object_is_kept() {
        let d = decls();
        let ok = r#"{"method":"widget_data","params":{"widget":"queue","data":{"n":3}}}"#;
        assert_eq!(accept_frame(ok, &d), Some(("queue".into(), json!({"n": 3}))));
        for bad in [
            r#"{"method":"widget_data","params":{"widget":"limits","data":{"n":3}}}"#,
            r#"{"method":"widget_data","params":{"widget":"nope","data":{"n":3}}}"#,
            r#"{"method":"widget_data","params":{"widget":"queue","data":[1]}}"#,
            r#"{"method":"emit","params":{"widget":"queue","data":{}}}"#,
            "not json",
        ] {
            assert_eq!(accept_frame(bad, &d), None, "{bad}");
        }
        let big = format!(
            r#"{{"method":"widget_data","params":{{"widget":"queue","data":{{"s":"{}"}}}}}}"#,
            "x".repeat(MAX_LINE)
        );
        assert_eq!(accept_frame(&big, &d), None);
    }

    #[test]
    fn the_helper_is_found_by_os_and_cpu() {
        let p = helper_path(Path::new("/p"));
        assert!(p.starts_with("/p/helper"));
        assert!(p.to_string_lossy().contains(std::env::consts::ARCH));
    }
}
