//! Managed settings per CLI (docs/design/setup-profiles.md §9).
//!
//! The profile's enforced values go into one system-level managed file per
//! agent CLI. The runner only ever writes its own copy under
//! `<state>/managed/<cli>/`; the system path is a root-owned symlink to it,
//! made by the hosted image or once by `sudo tmuxedo-runner managed install`
//! (D-SP5). Without the symlink the values still reach the agent through the
//! pane env (locked env is the layer over web's shell env), and the step says
//! "applied, not enforced".
//!
//! | CLI | System path | What goes in |
//! |---|---|---|
//! | Claude Code | `<managed dir>/managed-settings.d/tmuxedo.json` (a drop-in next to the admin's own `managed-settings.json`, which stays untouched) | `env` (locked, non-secret), `enabledPlugins` (from `plugins.claude.enabledPlugins` when `plugins.claude` is locked) |
//! | Codex | `/etc/codex/managed_config.toml` (`/etc/codex/config.toml` holds the hosted image's managed hooks) | `[shell_environment_policy.set]` for locked env, so a user's `inherit`/`exclude` cannot strip it from the commands Codex runs |
//! | Cursor | none: `/etc/cursor/hooks.json` is hooks only | nothing; never enforced |
//!
//! The managed dirs were checked against Claude Code 2.1.332's binary: Linux
//! `/etc/claude-code`, macOS `/Library/Application Support/ClaudeCode`,
//! Windows `C:\Program Files\ClaudeCode`, each with a `managed-settings.d/`
//! drop-in directory read after `managed-settings.json`.
//!
//! These files are readable by every local user, so they carry no secret
//! values: secret references and the deny list below never reach them.
//!
//! The hash of what the runner last wrote is kept in `applied.json`; a copy
//! that no longer matches it was edited by hand ([`hand_edited`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tmuxedo_protocol::profiles::{EnvEntry, Profile, Step, StepResult};

/// What a managed step says when the system path does not point at the runner's file.
pub const NOT_ENFORCED: &str = "applied, not enforced: run `sudo tmuxedo-runner managed install` to enforce";
/// The drop-in's file name inside Claude's `managed-settings.d/`.
pub const CLAUDE_DROP_IN: &str = "tmuxedo.json";
/// At most this many `enabledPlugins` entries are written.
const MAX_CLAUDE_PLUGINS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cli {
    Claude,
    Codex,
}

impl Cli {
    pub const ALL: [Cli; 2] = [Cli::Claude, Cli::Codex];

    pub fn id(self) -> &'static str {
        match self {
            Cli::Claude => "claude",
            Cli::Codex => "codex",
        }
    }

    fn file(self) -> &'static str {
        match self {
            Cli::Claude => "managed-settings.json",
            Cli::Codex => "managed_config.toml",
        }
    }
}

/// `<state>/managed`.
pub fn root(state_dir: &Path) -> PathBuf {
    state_dir.join("managed")
}

/// The runner's own copy, which the system path links to.
pub fn target(state_dir: &Path, cli: Cli) -> PathBuf {
    root(state_dir).join(cli.id()).join(cli.file())
}

/// Claude Code's managed directory on `os` (`std::env::consts::OS` values).
pub fn claude_dir(os: &str) -> PathBuf {
    match os {
        "macos" => PathBuf::from("/Library/Application Support/ClaudeCode"),
        "windows" => PathBuf::from(r"C:\Program Files\ClaudeCode"),
        _ => PathBuf::from("/etc/claude-code"),
    }
}

/// The system path the CLI reads as managed, or None where there is none.
pub fn system_path(cli: Cli, os: &str) -> Option<PathBuf> {
    match cli {
        Cli::Claude => Some(claude_dir(os).join("managed-settings.d").join(CLAUDE_DROP_IN)),
        Cli::Codex if os == "windows" => None,
        Cli::Codex => Some(PathBuf::from("/etc/codex/managed_config.toml")),
    }
}

/// Never in a managed file: the runner sets these per launch, and managed env
/// would win over it (§9 "Merging with existing per-launch config").
pub fn denied(name: &str) -> bool {
    name == "OTEL_EXPORTER_OTLP_HEADERS" || name.starts_with("TMUXEDO_") || name.starts_with("AIMUX_")
}

/// The env a managed file carries: locked literal entries, the deny list
/// aside. Unlocked entries stay in the pane env so a user can still change
/// them; secret references never reach a world-readable file.
pub fn managed_env(p: &Profile) -> BTreeMap<String, String> {
    p.env
        .iter()
        .filter(|(name, _)| !denied(name) && p.is_locked(&format!("env.{name}")))
        .filter_map(|(name, e)| match e {
            EnvEntry::Value { value } => Some((name.clone(), value.clone())),
            EnvEntry::Secret { .. } => None,
        })
        .collect()
}

/// `name@marketplace`, as Claude Code keys `enabledPlugins`.
fn valid_claude_plugin(k: &str) -> bool {
    let part = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    matches!(k.split_once('@'), Some((n, m)) if part(n) && part(m))
}

/// Claude Code plugins the profile enables or disables: the document's
/// `plugins.claude.enabledPlugins`, only while `plugins.claude` is locked.
pub fn claude_plugins(p: &Profile) -> BTreeMap<String, bool> {
    if !p.is_locked("plugins.claude") {
        return BTreeMap::new();
    }
    p.doc
        .pointer("/plugins/claude/enabledPlugins")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(k, _)| valid_claude_plugin(k))
                .filter_map(|(k, v)| Some((k.clone(), v.as_bool()?)))
                .take(MAX_CLAUDE_PLUGINS)
                .collect()
        })
        .unwrap_or_default()
}

/// Claude's drop-in, or None when the profile enforces nothing for it.
pub fn claude_doc(p: &Profile) -> Option<String> {
    let env = managed_env(p);
    let plugins = claude_plugins(p);
    if env.is_empty() && plugins.is_empty() {
        return None;
    }
    let mut o = Map::new();
    if !env.is_empty() {
        o.insert("env".into(), json!(env));
    }
    if !plugins.is_empty() {
        o.insert("enabledPlugins".into(), json!(plugins));
    }
    let mut s = serde_json::to_string_pretty(&Value::Object(o)).ok()?;
    s.push('\n');
    Some(s)
}

/// Codex's `managed_config.toml`, or None when the profile enforces nothing for it.
pub fn codex_doc(p: &Profile) -> Option<String> {
    let env = managed_env(p);
    if env.is_empty() {
        return None;
    }
    let mut set = toml::Table::new();
    for (k, v) in env {
        set.insert(k, toml::Value::String(v));
    }
    let mut policy = toml::Table::new();
    policy.insert("set".into(), toml::Value::Table(set));
    let mut doc = toml::Table::new();
    doc.insert("shell_environment_policy".into(), toml::Value::Table(policy));
    let body = toml::to_string(&doc).ok()?;
    Some(format!(
        "# Written by tmuxedo-runner from this machine's setup profile. Do not edit:\n# the next apply rewrites it, and a hand edit is reported as drift.\n{body}"
    ))
}

pub fn doc_for(cli: Cli, p: &Profile) -> Option<String> {
    match cli {
        Cli::Claude => claude_doc(p),
        Cli::Codex => codex_doc(p),
    }
}

/// Bring the runner's copy to `content` (None removes it). True when it changed.
/// Mode 0644 in a 0755 directory: the CLI may run as another user, and the
/// file holds no secrets.
pub fn write(state_dir: &Path, cli: Cli, content: Option<&str>) -> Result<bool, String> {
    let path = target(state_dir, cli);
    let now = std::fs::read(&path).ok();
    match content {
        None => {
            if now.is_none() {
                return Ok(false);
            }
            std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(true)
        }
        Some(c) if now.as_deref() == Some(c.as_bytes()) => Ok(false),
        Some(c) => {
            let dir = path.parent().ok_or("path has no parent")?;
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let tmp = dir.join(format!(".{}.tmp{}", cli.file(), std::process::id()));
            std::fs::write(&tmp, c).map_err(|e| format!("{}: {e}", tmp.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644));
            }
            std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(true)
        }
    }
}

/// Is `link` a symlink to the runner's copy?
pub fn links_to(link: &Path, state_dir: &Path, cli: Cli) -> bool {
    std::fs::read_link(link).is_ok_and(|t| t == target(state_dir, cli))
}

/// Does the CLI read the runner's copy as managed on this machine?
pub fn enforced(state_dir: &Path, cli: Cli) -> bool {
    system_path(cli, std::env::consts::OS).is_some_and(|l| links_to(&l, state_dir, cli))
}

/// What the runner's copy holds when the profile enforces nothing but the
/// system path links to it: an empty document, so the CLI never meets a
/// dangling managed link.
pub fn placeholder(cli: Cli) -> &'static str {
    match cli {
        Cli::Claude => "{}\n",
        Cli::Codex => "# Written by tmuxedo-runner: this machine's setup profile enforces nothing for Codex.\n",
    }
}

/// At runner start: a linked system path whose copy is missing gets the
/// placeholder, so a machine that never received a profile has no dangling link.
pub fn ensure_placeholders(state_dir: &Path, linked: impl Fn(Cli) -> bool) {
    for cli in Cli::ALL {
        if linked(cli) && !target(state_dir, cli).exists() {
            if let Err(e) = write(state_dir, cli, Some(placeholder(cli))) {
                crate::log!("managed: {}: {e}", cli.id());
            }
        }
    }
}

fn hash(content: &[u8]) -> String {
    hex::encode(Sha256::digest(content))
}

/// The CLIs whose copy is no longer what the runner last wrote (`wrote`: CLI
/// id to content hash): changed or removed by hand. A new profile alone is not
/// an edit. The one answer for the drift check and the pass.
pub fn hand_edited(state_dir: &Path, wrote: &BTreeMap<String, String>) -> Vec<Cli> {
    Cli::ALL
        .into_iter()
        .filter(|&cli| {
            wrote
                .get(cli.id())
                .is_some_and(|h| std::fs::read(target(state_dir, cli)).ok().map(|b| hash(&b)).as_ref() != Some(h))
        })
        .collect()
}

/// The reconcile pass's managed steps (`managed.claude`, `managed.codex`):
/// `failed` when the write fails; `changed` / `ok` for a CLI the profile
/// enforces something for, noting when the system path is not linked yet;
/// `changed` once when that stops (the file is removed, or emptied while
/// linked); nothing for a CLI that had and has nothing. Also returns the CLIs
/// whose hand edit this pass overwrote, and records in `wrote` what it wrote.
pub fn apply(
    state_dir: &Path,
    p: &Profile,
    linked: impl Fn(Cli) -> bool,
    wrote: &mut BTreeMap<String, String>,
) -> (Vec<Step>, Vec<Cli>) {
    let edited = hand_edited(state_dir, wrote);
    let mut put_back = vec![];
    let mut steps = vec![];
    for cli in Cli::ALL {
        let real = doc_for(cli, p);
        let is_linked = linked(cli);
        let content = real.clone().or_else(|| is_linked.then(|| placeholder(cli).to_string()));
        let before = std::fs::read(target(state_dir, cli)).ok();
        let had_real = before.as_deref().is_some_and(|b| b != placeholder(cli).as_bytes());
        let key = format!("managed.{}", cli.id());
        let written = write(state_dir, cli, content.as_deref());
        // A failed write keeps no record: the step says so, and the drift check does not retry it for ever.
        match content.as_deref().filter(|_| written.is_ok()) {
            Some(c) => wrote.insert(cli.id().into(), hash(c.as_bytes())),
            None => wrote.remove(cli.id()),
        };
        if written.is_ok() && edited.contains(&cli) {
            put_back.push(cli);
        }
        let step = match written {
            Err(e) => Step::new(key, StepResult::Failed).because(e),
            Ok(changed) if real.is_none() => {
                if !(changed && had_real) {
                    continue;
                }
                Step::new(key, StepResult::Changed)
            }
            Ok(changed) => {
                let s = Step::new(key, if changed { StepResult::Changed } else { StepResult::Ok });
                if is_linked {
                    s
                } else {
                    s.because(NOT_ENFORCED)
                }
            }
        };
        steps.push(step);
    }
    (steps, put_back)
}

/// `tmuxedo-runner managed install` (as root): link each system path to the
/// runner's copy in `state_dir`. A system path that is already something
/// else (an admin's own file) is left alone and reported.
#[cfg(unix)]
pub fn install(state_dir: &Path) -> Result<Vec<String>, String> {
    use std::os::unix::fs::MetadataExt;
    let owner = std::fs::metadata(state_dir).map_err(|e| format!("{}: {e}", state_dir.display()))?;
    let (uid, gid) = (owner.uid(), owner.gid());
    let mut said = vec![];
    let mut refused = vec![];
    for cli in Cli::ALL {
        let Some(link) = system_path(cli, std::env::consts::OS) else {
            continue;
        };
        if links_to(&link, state_dir, cli) {
            said.push(format!("{}: already linked", link.display()));
            continue;
        }
        if link.symlink_metadata().is_ok() {
            refused.push(format!(
                "{}: exists and is not tmuxedo's; left alone (move it aside to let tmuxedo manage it)",
                link.display()
            ));
            continue;
        }
        // The runner's side: created as the state dir's owner so the
        // unprivileged runner can write it.
        let t = target(state_dir, cli);
        for d in [root(state_dir), t.parent().unwrap().to_path_buf()] {
            if !d.exists() {
                std::fs::create_dir(&d).map_err(|e| format!("{}: {e}", d.display()))?;
                std::os::unix::fs::chown(&d, Some(uid), Some(gid)).map_err(|e| format!("{}: {e}", d.display()))?;
            }
        }
        let parent = link.parent().unwrap();
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        std::os::unix::fs::symlink(&t, &link).map_err(|e| format!("{}: {e}", link.display()))?;
        said.push(format!("{} -> {}", link.display(), t.display()));
    }
    if refused.is_empty() {
        Ok(said)
    } else {
        said.extend(refused);
        Err(said.join("\n"))
    }
}

/// `tmuxedo-runner managed uninstall`: remove the links that point at this
/// runner's copies (and nothing else).
#[cfg(unix)]
pub fn uninstall(state_dir: &Path) -> Result<Vec<String>, String> {
    let mut said = vec![];
    for cli in Cli::ALL {
        let Some(link) = system_path(cli, std::env::consts::OS) else {
            continue;
        };
        if links_to(&link, state_dir, cli) {
            std::fs::remove_file(&link).map_err(|e| format!("{}: {e}", link.display()))?;
            said.push(format!("removed {}", link.display()));
        }
    }
    Ok(said)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmuxedo_protocol::profiles::parse_profile;

    const H: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    fn profile(doc: Value, locked: &[&str]) -> Profile {
        parse_profile(&json!({"v": 1, "hash": H, "version": 1, "doc": doc, "locked": locked})).unwrap()
    }

    fn sample() -> Profile {
        profile(
            json!({"v": 1,
            "plugins": {"claude": {"enabled": true, "lock": true,
                "enabledPlugins": {"tools@team": true, "noisy@market": false, "bad key": true, "x@y": "yes"}}},
            "env": {
                "NODE_OPTIONS": {"value": "--max-old-space-size=4096"},
                "EDITOR": {"value": "vim"},
                "OTEL_EXPORTER_OTLP_HEADERS": {"value": "Authorization=x"},
                "NPM_TOKEN": {"secret": "NPM_TOKEN", "to": ["pane"]}
            }}),
            &[
                "plugins.claude",
                "env.NODE_OPTIONS",
                "env.OTEL_EXPORTER_OTLP_HEADERS",
                "env.NPM_TOKEN",
            ],
        )
    }

    // proof:setup-profiles/managed
    #[test]
    fn claude_drop_in_holds_locked_env_and_plugins_only_proof_setup_profiles_managed() {
        let p = sample();
        let v: Value = serde_json::from_str(&claude_doc(&p).unwrap()).unwrap();
        assert_eq!(
            v,
            json!({"env": {"NODE_OPTIONS": "--max-old-space-size=4096"},
                   "enabledPlugins": {"tools@team": true, "noisy@market": false}})
        );
        // Unlocked env, a secret ref and the deny list never reach it.
        let s = claude_doc(&p).unwrap();
        for absent in ["EDITOR", "NPM_TOKEN", "OTEL_EXPORTER_OTLP_HEADERS"] {
            assert!(!s.contains(absent), "{absent} leaked");
        }
    }

    #[test]
    fn plugins_need_the_claude_lock() {
        let mut p = sample();
        p.locked.remove("plugins.claude");
        assert!(claude_plugins(&p).is_empty());
        assert!(!claude_doc(&p).unwrap().contains("enabledPlugins"));
    }

    #[test]
    fn nothing_locked_writes_nothing() {
        let p = profile(json!({"v": 1, "env": {"EDITOR": {"value": "vim"}}}), &[]);
        assert_eq!(claude_doc(&p), None);
        assert_eq!(codex_doc(&p), None);
    }

    #[test]
    fn codex_managed_config_sets_locked_env_for_its_commands() {
        let p = sample();
        let s = codex_doc(&p).unwrap();
        let t: toml::Table = toml::from_str(&s).unwrap();
        let set = t["shell_environment_policy"]["set"].as_table().unwrap();
        assert_eq!(set.len(), 1);
        assert_eq!(set["NODE_OPTIONS"].as_str(), Some("--max-old-space-size=4096"));
    }

    #[test]
    fn codex_escapes_values() {
        let p = profile(
            json!({"v": 1, "env": {"WEIRD": {"value": "a\"b\\c ]=[x]"}}}),
            &["env.WEIRD"],
        );
        let t: toml::Table = toml::from_str(&codex_doc(&p).unwrap()).unwrap();
        assert_eq!(
            t["shell_environment_policy"]["set"]["WEIRD"].as_str(),
            Some("a\"b\\c ]=[x]")
        );
    }

    #[test]
    fn system_paths_per_os() {
        assert_eq!(
            system_path(Cli::Claude, "linux").unwrap(),
            PathBuf::from("/etc/claude-code/managed-settings.d/tmuxedo.json")
        );
        assert_eq!(
            system_path(Cli::Claude, "macos").unwrap(),
            PathBuf::from("/Library/Application Support/ClaudeCode/managed-settings.d/tmuxedo.json")
        );
        assert!(system_path(Cli::Claude, "windows")
            .unwrap()
            .starts_with(r"C:\Program Files\ClaudeCode"));
        assert_eq!(
            system_path(Cli::Codex, "linux").unwrap(),
            PathBuf::from("/etc/codex/managed_config.toml")
        );
        assert_eq!(system_path(Cli::Codex, "windows"), None);
    }

    #[test]
    fn apply_compares_before_it_writes_and_removes_when_unlocked() {
        let d = tempfile::tempdir().unwrap();
        let p = sample();
        let mut wrote = BTreeMap::new();
        let mut apply = |dir: &Path, p: &Profile, linked: fn(Cli) -> bool| super::apply(dir, p, linked, &mut wrote).0;
        let steps = apply(d.path(), &p, |_| false);
        assert_eq!(steps.len(), 2);
        assert!(steps.iter().all(|s| s.result == StepResult::Changed));
        assert!(steps.iter().all(|s| s.error.as_deref() == Some(NOT_ENFORCED)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(target(d.path(), Cli::Claude)).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, 0o644);
        }

        // Same profile again: ok, no write; linked: no note.
        let steps = apply(d.path(), &p, |_| true);
        assert!(steps.iter().all(|s| s.result == StepResult::Ok && s.error.is_none()));

        // A hand edit of the runner's copy is put back.
        std::fs::write(target(d.path(), Cli::Claude), "{}").unwrap();
        let steps = apply(d.path(), &p, |_| true);
        assert_eq!(steps[0].result, StepResult::Changed);

        // Nothing locked any more, linked: emptied (never a dangling link), then no steps.
        let open = profile(json!({"v": 1}), &[]);
        let steps = apply(d.path(), &open, |_| true);
        assert_eq!(steps.len(), 2);
        assert!(steps.iter().all(|s| s.result == StepResult::Changed));
        assert_eq!(std::fs::read_to_string(target(d.path(), Cli::Claude)).unwrap(), "{}\n");
        assert!(apply(d.path(), &open, |_| true).is_empty());

        // Not linked: the placeholders go too, silently.
        assert!(apply(d.path(), &open, |_| false).is_empty());
        assert!(!target(d.path(), Cli::Claude).exists());
        assert!(!target(d.path(), Cli::Codex).exists());

        // A fresh linked machine with nothing locked gets placeholders and no steps.
        let fresh = tempfile::tempdir().unwrap();
        assert!(apply(fresh.path(), &open, |_| true).is_empty());
        assert!(target(fresh.path(), Cli::Codex).exists());

        // Runner start with no profile: placeholders only where linked.
        let boot = tempfile::tempdir().unwrap();
        ensure_placeholders(boot.path(), |c| c == Cli::Claude);
        assert!(target(boot.path(), Cli::Claude).exists());
        assert!(!target(boot.path(), Cli::Codex).exists());
    }

    #[test]
    fn a_hand_edit_is_told_from_a_new_profile() {
        let d = tempfile::tempdir().unwrap();
        let mut wrote = BTreeMap::new();
        assert!(apply(d.path(), &sample(), |_| false, &mut wrote).1.is_empty());
        // Another profile rewrites the files: not an edit.
        let other = profile(json!({"v": 1, "env": {"A": {"value": "1"}}}), &["env.A"]);
        assert!(hand_edited(d.path(), &wrote).is_empty());
        assert!(apply(d.path(), &other, |_| false, &mut wrote).1.is_empty());
        // Changed and removed by hand: both found, put back by the next pass.
        std::fs::write(target(d.path(), Cli::Claude), "{}").unwrap();
        std::fs::remove_file(target(d.path(), Cli::Codex)).unwrap();
        assert_eq!(hand_edited(d.path(), &wrote), Cli::ALL);
        assert_eq!(apply(d.path(), &other, |_| false, &mut wrote).1, Cli::ALL);
        assert!(hand_edited(d.path(), &wrote).is_empty());
    }

    #[test]
    fn links_to_reads_the_symlink() {
        let d = tempfile::tempdir().unwrap();
        let link = d.path().join("link.json");
        assert!(!links_to(&link, d.path(), Cli::Claude));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target(d.path(), Cli::Claude), &link).unwrap();
            assert!(links_to(&link, d.path(), Cli::Claude));
            assert!(!links_to(&link, d.path(), Cli::Codex));
        }
    }
}
