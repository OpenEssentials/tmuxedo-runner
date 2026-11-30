//! A chat's own MCP choice (`chat.start {mcp: {servers?, strict?}}`,
//! docs/protocol.md "Agent chat"): the MCP servers it keeps, named the way
//! Claude Code names them, and with `strict` only those.
//!
//! Names are looked up where Claude Code itself keeps servers, nearest
//! first: the folder's entry in `.claude.json` (local scope), `.mcp.json` in
//! the chat's folder or one above it up to the repository root (project),
//! `.claude.json`'s own `mcpServers` (user), and the enabled plugins'
//! servers as `plugin:<plugin>:<server>` (with `${CLAUDE_PLUGIN_ROOT}` filled
//! in, since a strict config is read outside the plugin). A name found
//! nowhere is `unknown_mcp_server`: never dropped without a word.
//!
//! Strict: the definitions found go into `mcp.json` in the session's folder
//! (0600, rewritten at every start so a changed server is picked up), passed
//! with the plugin's `mcp_config_flag` and `mcp_strict_flag`, and the
//! plugin's `mcp_strict_env` is set (no claude.ai connectors). Not strict:
//! the names are checked and kept, and the CLI loads its servers as it
//! always does.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use tmuxedo_protocol::chat::{ChatMcp, MAX_MCP_NAME, MAX_MCP_SERVERS};

use crate::api::{err, ApiErr};
use crate::plugin::manifest::ChatSection;

/// A config file larger than this is not read.
const MAX_FILE: u64 = 16 * 1024 * 1024;
/// The file a strict chat's servers are written to, in its session folder.
pub const FILE: &str = "mcp.json";

/// Where Claude Code keeps its configuration, as the chat's child sees it.
pub struct ClaudeFiles {
    /// `.claude.json` (`$CLAUDE_CONFIG_DIR/.claude.json`, else `~/.claude.json`).
    pub claude_json: PathBuf,
    /// `$CLAUDE_CONFIG_DIR`, else `~/.claude` (plugins, settings).
    pub config_dir: PathBuf,
}

/// A name the CLI could give a server: printable, no control characters.
fn ok_name(n: &str) -> bool {
    !n.trim().is_empty() && n.chars().count() <= MAX_MCP_NAME && !n.chars().any(char::is_control)
}

/// `mcp` from a `chat.start`: absent or null is None. Its shape is checked
/// here; whether the names exist, when the CLI starts ([`resolve`]).
pub fn param(p: &Value, c: &ChatSection, agent: &str) -> Result<Option<ChatMcp>, ApiErr> {
    let v = match p.get("mcp") {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let bad = |m: String| err("invalid_mcp", m);
    let o = v
        .as_object()
        .ok_or_else(|| bad("mcp is an object {servers?, strict?}".into()))?;
    if let Some(k) = o.keys().find(|k| !matches!(k.as_str(), "servers" | "strict")) {
        return Err(bad(format!("mcp has no field {}", super::claude::cut(k, 40))));
    }
    let strict = match o.get("strict") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(bad("mcp.strict is true or false".into())),
    };
    let mut servers: Vec<String> = vec![];
    match o.get("servers") {
        None | Some(Value::Null) => {}
        Some(Value::Array(a)) => {
            if a.len() > MAX_MCP_SERVERS {
                return Err(bad(format!("mcp.servers has at most {MAX_MCP_SERVERS} names")));
            }
            for n in a {
                let n = n.as_str().map(str::trim).filter(|n| ok_name(n)).ok_or_else(|| {
                    bad(format!(
                        "mcp.servers holds server names (at most {MAX_MCP_NAME} characters)"
                    ))
                })?;
                if !servers.iter().any(|s| s == n) {
                    servers.push(n.to_string());
                }
            }
        }
        Some(_) => return Err(bad("mcp.servers is a list of names".into())),
    }
    if c.mcp_config_flag.is_empty() || c.mcp_strict_flag.is_empty() {
        return Err(err(
            "mcp_unsupported",
            format!("{agent} chats cannot pick their MCP servers yet"),
        ));
    }
    Ok(Some(ChatMcp { servers, strict }))
}

fn read_json(p: &Path) -> Option<Value> {
    let m = std::fs::metadata(p).ok()?;
    if !m.is_file() || m.len() > MAX_FILE {
        return None;
    }
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

/// Every server an object's `mcpServers` defines, into `out` unless a nearer scope has it.
fn take(v: Option<&Value>, out: &mut Map<String, Value>, rename: impl Fn(&str) -> String) {
    if let Some(o) = v.and_then(|v| v.get("mcpServers")).and_then(Value::as_object) {
        for (k, def) in o {
            if def.is_object() {
                out.entry(rename(k)).or_insert_with(|| def.clone());
            }
        }
    }
}

/// `${CLAUDE_PLUGIN_ROOT}` in every string of a plugin's server, filled in.
fn fill_root(v: &mut Value, root: &str) {
    match v {
        Value::String(s) if s.contains("${CLAUDE_PLUGIN_ROOT}") => *s = s.replace("${CLAUDE_PLUGIN_ROOT}", root),
        Value::Array(a) => a.iter_mut().for_each(|x| fill_root(x, root)),
        Value::Object(o) => o.values_mut().for_each(|x| fill_root(x, root)),
        _ => {}
    }
}

/// The servers of the plugins enabled in `settings.json`, as `plugin:<plugin>:<server>`.
fn plugin_servers(f: &ClaudeFiles, out: &mut Map<String, Value>) {
    let enabled: Vec<String> = read_json(&f.config_dir.join("settings.json"))
        .and_then(|s| s.get("enabledPlugins").and_then(Value::as_object).cloned())
        .map(|o| {
            o.into_iter()
                .filter(|(_, on)| on == &Value::Bool(true))
                .map(|(k, _)| k)
                .collect()
        })
        .unwrap_or_default();
    let Some(installed) = read_json(&f.config_dir.join("plugins/installed_plugins.json")) else {
        return;
    };
    for key in enabled {
        let plugin = key.split('@').next().unwrap_or(&key).to_string();
        let Some(root) = installed["plugins"][&key]
            .as_array()
            .and_then(|a| a.iter().find_map(|i| i["installPath"].as_str()))
            .map(str::to_owned)
        else {
            continue;
        };
        let dir = Path::new(&root);
        let mut found = Map::new();
        take(read_json(&dir.join(".mcp.json")).as_ref(), &mut found, str::to_owned);
        take(
            read_json(&dir.join(".claude-plugin/plugin.json")).as_ref(),
            &mut found,
            str::to_owned,
        );
        for (name, mut def) in found {
            fill_root(&mut def, &root);
            out.entry(format!("plugin:{plugin}:{name}")).or_insert(def);
        }
    }
}

/// Every MCP server Claude Code would load in `cwd`, by the name it gives
/// it, nearest scope first (local, project, user, plugins).
pub fn available(f: &ClaudeFiles, cwd: &Path) -> Map<String, Value> {
    let mut out = Map::new();
    let cj = read_json(&f.claude_json);
    if let Some(cj) = &cj {
        let key = cwd.to_string_lossy();
        take(
            cj.get("projects").and_then(|p| p.get(key.as_ref())),
            &mut out,
            str::to_owned,
        );
    }
    for d in cwd.ancestors() {
        take(read_json(&d.join(".mcp.json")).as_ref(), &mut out, str::to_owned);
        if d.join(".git").exists() {
            break;
        }
    }
    take(cj.as_ref(), &mut out, str::to_owned);
    plugin_servers(f, &mut out);
    out
}

/// The definitions of `m.servers` in `cwd`, by name; a name found
/// nowhere is `unknown_mcp_server` (all such names, cut to a line).
pub fn resolve(m: &ChatMcp, f: &ClaudeFiles, cwd: &Path) -> Result<Map<String, Value>, ApiErr> {
    if m.servers.is_empty() {
        return Ok(Map::new());
    }
    let have = available(f, cwd);
    let missing: Vec<&str> = m
        .servers
        .iter()
        .filter(|n| !have.contains_key(n.as_str()))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(err(
            "unknown_mcp_server",
            format!(
                "this machine has no MCP server {} for {}",
                super::claude::cut(&missing.join(", "), 200),
                cwd.display()
            ),
        ));
    }
    Ok(m.servers
        .iter()
        .filter_map(|n| have.get(n).map(|d| (n.clone(), d.clone())))
        .collect())
}

/// Write a strict chat's config (0600) and say where it is.
pub fn write(dir: &Path, servers: Map<String, Value>) -> Result<PathBuf, ApiErr> {
    use crate::platform::fs::OpenOptionsExt;
    use std::io::Write;
    let path = dir.join(FILE);
    let body = serde_json::to_string_pretty(&json!({ "mcpServers": servers })).unwrap_or_default() + "\n";
    let _ = std::fs::remove_file(&path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| err("internal", format!("could not write the chat's MCP config: {e}")))?;
    f.write_all(body.as_bytes())
        .map_err(|e| err("internal", format!("could not write the chat's MCP config: {e}")))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat() -> ChatSection {
        ChatSection {
            mcp_config_flag: "--mcp-config".into(),
            mcp_strict_flag: "--strict-mcp-config".into(),
            ..Default::default()
        }
    }

    fn put(p: &Path, v: Value) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, serde_json::to_string(&v).unwrap()).unwrap();
    }

    #[test]
    fn param_shape_proof_setup_profiles_chat_mcp() {
        let c = chat();
        assert_eq!(param(&json!({}), &c, "Claude").unwrap(), None);
        assert_eq!(param(&json!({"mcp": null}), &c, "Claude").unwrap(), None);
        let m = param(
            &json!({"mcp": {"servers": ["memory", " memory ", "plugin:cortex:cortex"], "strict": true}}),
            &c,
            "Claude",
        )
        .unwrap()
        .unwrap();
        assert_eq!(m.servers, ["memory", "plugin:cortex:cortex"]);
        assert!(m.strict);
        assert_eq!(
            param(&json!({"mcp": {}}), &c, "Claude").unwrap(),
            Some(ChatMcp::default())
        );
        for bad in [
            json!("memory"),
            json!({"servers": "memory"}),
            json!({"servers": [1]}),
            json!({"servers": [""]}),
            json!({"servers": ["a\nb"]}),
            json!({"servers": ["x".repeat(MAX_MCP_NAME + 1)]}),
            json!({"servers": vec!["a"; MAX_MCP_SERVERS + 1]}),
            json!({"strict": "yes"}),
            json!({"other": 1}),
        ] {
            let e = param(&json!({ "mcp": bad }), &c, "Claude").unwrap_err();
            assert_eq!(e.code, "invalid_mcp", "{bad}");
        }
        let e = param(&json!({"mcp": {"strict": true}}), &ChatSection::default(), "Codex").unwrap_err();
        assert_eq!(e.code, "mcp_unsupported");
    }

    #[test]
    fn names_resolve_nearest_scope_first_and_plugins_get_their_root() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        let repo = home.join("repo");
        let cwd = repo.join("sub");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let f = ClaudeFiles {
            claude_json: home.join(".claude.json"),
            config_dir: home.join(".claude"),
        };
        put(
            &f.claude_json,
            json!({
                "mcpServers": {"memory": {"command": "user-mem"}, "github": {"command": "gh"}},
                "projects": {cwd.to_string_lossy(): {"mcpServers": {"memory": {"command": "local-mem"}}}},
            }),
        );
        put(
            &repo.join(".mcp.json"),
            json!({"mcpServers": {"github": {"command": "project-gh"}}}),
        );
        // Above the repository root: not this folder's project.
        put(
            &home.join(".mcp.json"),
            json!({"mcpServers": {"outside": {"command": "x"}}}),
        );
        let root = home.join("cache/cortex/0.1");
        put(
            &root.join(".mcp.json"),
            json!({"mcpServers": {"cortex": {"type": "http", "url": "https://c/v1/mcp",
                "headersHelper": "node \"${CLAUDE_PLUGIN_ROOT}/bin/c.mjs\" headers"}}}),
        );
        put(&root.join(".claude-plugin/plugin.json"), json!({"name": "cortex"}));
        put(
            &home.join("cache/off/.mcp.json"),
            json!({"mcpServers": {"off": {"command": "x"}}}),
        );
        put(
            &f.config_dir.join("plugins/installed_plugins.json"),
            json!({"plugins": {
                "cortex@cortex": [{"installPath": root.to_string_lossy()}],
                "off@m": [{"installPath": home.join("cache/off").to_string_lossy()}],
            }}),
        );
        put(
            &f.config_dir.join("settings.json"),
            json!({"enabledPlugins": {"cortex@cortex": true, "off@m": false}}),
        );

        let have = available(&f, &cwd);
        assert_eq!(have["memory"]["command"], "local-mem");
        assert_eq!(have["github"]["command"], "project-gh");
        assert!(!have.contains_key("outside"));
        assert!(!have.contains_key("plugin:off:off"), "a disabled plugin's server");
        let h = have["plugin:cortex:cortex"]["headersHelper"].as_str().unwrap();
        assert_eq!(h, format!("node \"{}/bin/c.mjs\" headers", root.display()));

        let m = ChatMcp {
            servers: vec!["plugin:cortex:cortex".into(), "memory".into()],
            strict: true,
        };
        let got = resolve(&m, &f, &cwd).unwrap();
        assert_eq!(got.keys().collect::<Vec<_>>(), ["memory", "plugin:cortex:cortex"]);
        let path = write(&cwd, got).unwrap();
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["mcpServers"]["memory"]["command"], "local-mem");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        let e = resolve(
            &ChatMcp {
                servers: vec!["memory".into(), "nope".into(), "plugin:off:off".into()],
                strict: false,
            },
            &f,
            &cwd,
        )
        .unwrap_err();
        assert_eq!(e.code, "unknown_mcp_server");
        assert!(e.message.contains("nope, plugin:off:off"), "{}", e.message);
        assert!(resolve(&ChatMcp::default(), &f, &cwd).unwrap().is_empty());
    }
}
