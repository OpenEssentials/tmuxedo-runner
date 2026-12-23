//! `runner.toml`: server URL and the machine's `tmr.` (pre-rename: `amr.`) token (mode 0600).

use crate::platform::fs::OpenOptionsExt;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunnerConfig {
    /// `https://tmuxedo.dev`
    pub server: String,
    /// `tmr.<lookup>.<secret>` (or a pre-rename `amr.…`)
    pub token: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "yes")]
    pub auto_update: bool,
    /// Keep each pane's recent output on disk and replay it after a holder
    /// restart when the layout matches (off by default).
    #[serde(default)]
    pub pane_history: bool,
    /// Lines of history each pane keeps (decision 0009). Default 50,000; a
    /// hosted machine 20,000. `TMUXEDO_HISTORY_LINES` overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_lines: Option<usize>,
    /// Memory cap for one pane's history lines, in MiB (default 32; hosted 8).
    /// `TMUXEDO_HISTORY_MIB` overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_mib: Option<usize>,
    /// Inject Claude Code hooks through a PATH shim (on by default).
    #[serde(default = "yes")]
    pub hooks: bool,
    /// Root for `worktree.create` checkouts (`~` allowed); default
    /// `~/.tmuxedo/worktrees`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_dir: Option<String>,
    /// Labels that let headless automation start tasks here (docs/design/headless-tasks.md §4);
    /// empty (the default) = no automation reaches this machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automation_labels: Vec<String>,
    /// Isolation modes for headless command tasks (`[isolation.user]`,
    /// `[isolation.container]`): a wrapper argv each (crate::isolation).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub isolation: std::collections::BTreeMap<String, crate::isolation::ModeConfig>,
    /// The most agent sessions this machine runs at once, set here at the
    /// machine (`tmuxedo config set max-sessions`; crate::session_limit).
    /// Absent = no local cap; the website's cap (if any) still applies, and
    /// the lower of the two wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sessions: Option<u32>,
    /// PEM file of extra CA certificates to trust besides the public roots,
    /// for a self-hosted instance on a private CA (crate::tls). Set at
    /// enrolment from `--ca-file` / `TMUXEDO_CA_FILE`; `TMUXEDO_CA_FILE`
    /// overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    /// `[sessions]`: how programs are found in what the runner starts
    /// (crate::agent_path::session_path). Set here at the machine, never by a
    /// caller: a chat's own env may not name PATH (CHAT_ENV_DENY).
    #[serde(default, skip_serializing_if = "SessionsConfig::is_default")]
    pub sessions: SessionsConfig,
}

/// Where a session's programs are looked up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PathMode {
    /// The runner's PATH, then the user's login-shell PATH and the known
    /// install folders: what a terminal on this machine finds. A runner
    /// started by launchd or systemd has a bare PATH, so without this an
    /// agent finds no `gh`, `node` or Homebrew tool.
    #[default]
    Login,
    /// The runner's own PATH, unchanged.
    Inherit,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionsConfig {
    #[serde(default)]
    pub path: PathMode,
    /// Absolute folders put in front, for tools the login shell does not know.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_prepend: Vec<String>,
}

impl SessionsConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

fn yes() -> bool {
    true
}

/// Pane history size (decision 0009): lines and a memory cap per pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistorySize {
    pub lines: usize,
    pub bytes: usize,
}

impl HistorySize {
    pub const DEFAULT: Self = Self {
        lines: 50_000,
        bytes: 32 << 20,
    };
    /// Hosted machines share a pod's memory request (512 MiB + a share per agent).
    pub const HOSTED: Self = Self {
        lines: 20_000,
        bytes: 8 << 20,
    };

    /// Environment, then `runner.toml`, then the default for this kind of machine.
    pub fn resolve(env_lines: Option<&str>, env_mib: Option<&str>, cfg: Option<&RunnerConfig>, hosted: bool) -> Self {
        let base = if hosted { Self::HOSTED } else { Self::DEFAULT };
        let lines = env_lines
            .and_then(|s| s.trim().parse().ok())
            .or(cfg.and_then(|c| c.history_lines))
            .unwrap_or(base.lines)
            .min(tmuxedo_emu::MAX_HISTORY_LINES);
        let mib: usize = env_mib
            .and_then(|s| s.trim().parse().ok())
            .or(cfg.and_then(|c| c.history_mib))
            .unwrap_or(base.bytes >> 20)
            .clamp(1, 1024);
        Self {
            lines,
            bytes: mib << 20,
        }
    }
}

impl RunnerConfig {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Write atomically with mode 0600 (the token is a credential).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = toml::to_string(self).map_err(|e| e.to_string())?;
        // The config folder is the runner's own (private on Windows: its DACL is what 0600 means there).
        if let Some(dir) = path.parent() {
            crate::platform::private_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        write_private(path, text.as_bytes())
    }
}

/// Create parents (0700) and write `bytes` to `path` with mode 0600, atomically.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or("path has no parent")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.tmp{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("f"),
        std::process::id()
    ));
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        crate::platform::set_file_mode(&f, 0o600).map_err(|e| e.to_string())?;
        f.write_all(bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// `https://host` → `wss://host/gw/runner`; `ws(s)://…` is used as given.
pub fn gateway_url(server: &str) -> String {
    let s = server.trim_end_matches('/');
    if s.starts_with("ws://") || s.starts_with("wss://") {
        return s.to_string();
    }
    if let Some(rest) = s.strip_prefix("https://") {
        return format!("wss://{rest}/gw/runner");
    }
    if let Some(rest) = s.strip_prefix("http://") {
        return format!("ws://{rest}/gw/runner");
    }
    format!("wss://{s}/gw/runner")
}

/// The HTTP origin for downloads and the device flow.
pub fn http_base(server: &str) -> String {
    let s = server.trim_end_matches('/');
    if let Some(rest) = s.strip_prefix("wss://") {
        return format!("https://{}", rest.split('/').next().unwrap_or(rest));
    }
    if let Some(rest) = s.strip_prefix("ws://") {
        return format!("http://{}", rest.split('/').next().unwrap_or(rest));
    }
    if s.starts_with("http://") || s.starts_with("https://") {
        return s.to_string();
    }
    format!("https://{s}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::fs::PermissionsExt;

    #[test]
    fn urls() {
        assert_eq!(gateway_url("https://tmuxedo.dev/"), "wss://tmuxedo.dev/gw/runner");
        assert_eq!(gateway_url("http://127.0.0.1:9"), "ws://127.0.0.1:9/gw/runner");
        assert_eq!(gateway_url("ws://127.0.0.1:9/x"), "ws://127.0.0.1:9/x");
        assert_eq!(http_base("wss://a.b/gw/runner"), "https://a.b");
        assert_eq!(http_base("https://a.b/"), "https://a.b");
    }

    #[test]
    fn saves_0600_and_loads() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sub/runner.toml");
        let c = RunnerConfig {
            server: "https://x".into(),
            token: "amr.a.b".into(),
            name: Some("box".into()),
            auto_update: true,
            pane_history: false,
            history_lines: Some(1234),
            history_mib: None,
            hooks: true,
            worktree_dir: Some("~/wt".into()),
            automation_labels: vec!["ci".into()],
            ca_file: Some("/etc/tmuxedo/ca.pem".into()),
            isolation: [(
                "user".to_string(),
                crate::isolation::ModeConfig {
                    wrapper: vec![
                        "/usr/bin/sudo".into(),
                        "-n".into(),
                        "-u".into(),
                        "task".into(),
                        "--".into(),
                    ],
                },
            )]
            .into(),
            max_sessions: Some(3),
            sessions: SessionsConfig {
                path: PathMode::Inherit,
                path_prepend: vec!["/opt/tools/bin".into()],
            },
        };
        c.save(&p).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(RunnerConfig::load(&p).unwrap(), c);
        let minimal: RunnerConfig = toml::from_str("server='s'\ntoken='t'").unwrap();
        assert!(minimal.auto_update);
        assert_eq!(minimal.history_lines, None);
        assert_eq!(minimal.max_sessions, None);
    }

    #[test]
    fn history_size_resolves_env_then_config_then_machine_kind() {
        let cfg: RunnerConfig = toml::from_str("server='s'\ntoken='t'\nhistory_lines=9000\nhistory_mib=4").unwrap();
        assert_eq!(HistorySize::resolve(None, None, None, false), HistorySize::DEFAULT);
        assert_eq!(HistorySize::resolve(None, None, None, true), HistorySize::HOSTED);
        assert_eq!(
            HistorySize::resolve(None, None, Some(&cfg), true),
            HistorySize {
                lines: 9000,
                bytes: 4 << 20
            }
        );
        assert_eq!(
            HistorySize::resolve(Some(" 70000 "), Some("64"), Some(&cfg), false),
            HistorySize {
                lines: 70_000,
                bytes: 64 << 20
            }
        );
        // Nonsense falls through; absurd values are bounded.
        assert_eq!(HistorySize::resolve(Some("lots"), Some("0"), None, false).lines, 50_000);
        assert_eq!(HistorySize::resolve(None, Some("0"), None, false).bytes, 1 << 20);
        assert_eq!(
            HistorySize::resolve(Some("999999999"), None, None, false).lines,
            tmuxedo_emu::MAX_HISTORY_LINES
        );
    }

    #[test]
    fn sessions_default_to_the_login_path_and_parse_both_modes() {
        let c: RunnerConfig = toml::from_str("server='s'\ntoken='t'").unwrap();
        assert_eq!(c.sessions, SessionsConfig::default());
        assert_eq!(
            c.sessions.path,
            PathMode::Login,
            "no setting: a session finds what a terminal finds"
        );
        let c: RunnerConfig =
            toml::from_str("server='s'\ntoken='t'\n[sessions]\npath='inherit'\npath_prepend=['/opt/x/bin']").unwrap();
        assert_eq!(c.sessions.path, PathMode::Inherit);
        assert_eq!(c.sessions.path_prepend, vec!["/opt/x/bin".to_string()]);
        assert!(toml::from_str::<RunnerConfig>("server='s'\ntoken='t'\n[sessions]\npath='nope'").is_err());
    }
}
