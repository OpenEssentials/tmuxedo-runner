//! `tmuxedo-shim`: the PATH stand-in for an agent CLI where there is no
//! `sh` (docs/design/windows.md §9.3).
//!
//! On Linux and macOS a plugin's shim is a `#!/bin/sh` script. On Windows
//! the runner copies this one small program into the pane's shim folder
//! under each name it stands in for (`claude.exe`, `codex.exe` …) and writes
//! beside it what the script would have said, as data: `<name>.shim.json`
//! ([`Spec`]). The program reads its own file name, loads that file, finds
//! the real program further down `PATH` (by `PATHEXT`), and starts it with
//! the plugin's arguments before the person's own, passing the exit code
//! through. Nothing is ever parsed by a shell.
//!
//! A plugin set's generated arguments are `argv.json` ([`ArgvFile`]), found
//! the same way as `argv.sh` is on Unix: the runner's `cli plugin-gen`.
//!
//! This file is the pure part (what to run), unit-tested on every OS;
//! `main.rs` does the system calls.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The spec's file name beside the shim: `<name>.shim.json`.
pub fn spec_name(name: &str) -> String {
    format!("{name}.shim.json")
}

/// The written format's version.
pub const VERSION: u32 = 1;

/// What one shim name does (the data of the Unix script).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Spec {
    pub v: u32,
    /// The real program's name, without an extension (`claude`).
    pub bin: String,
    /// A URL opener stand-in: run `<opener> open-url --program <bin> -- …`
    /// instead of looking for `bin` (the runner decides where a link goes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opener: Option<PathBuf>,
    /// Set before the agent starts (`launch.env`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// A first argument in this list runs the real program untouched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passthrough: Vec<String>,
    /// The real program's resolved path must contain this, or it runs untouched.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_contains: String,
    /// In a pane with a files folder: the flags that hand it over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Files>,
    /// The words put before the person's own arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prepend: Vec<Word>,
    /// Where the plugin set's `argv.json` is asked for, while the set has
    /// something for this plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<SetSource>,
    /// A CLI that reads only the last system-prompt flag: join them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join_prompt: Option<JoinPrompt>,
    /// Secrets bound to this agent's own environment, fetched at launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_env: Option<AgentEnv>,
}

/// One word of `prepend`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Word {
    /// Passed as it is.
    Plain(String),
    /// The hook settings file: this one unless the plugin set's `argv.json`
    /// names its own copy.
    HookSettings { hook_settings: String },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Files {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// The instructions file's name under `TMUXEDO_FILES_ROOT`.
    pub instructions_file: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetSource {
    /// The runner (`<exe> cli plugin-gen <root>`).
    pub exe: PathBuf,
    pub root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinPrompt {
    pub text: String,
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentEnv {
    /// The runner (`<exe> cli secret agent-env --json <plugin>`).
    pub exe: PathBuf,
    pub plugin: String,
}

/// `argv.json` of a generated scope: what `argv.sh` says on Unix.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ArgvFile {
    pub v: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// `addon-env.json`: secrets by name, fetched at launch
    /// (`<exe> cli secret addon-env --json <file>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addon_env: Option<PathBuf>,
    /// The scope's own copy of the hook settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_settings: Option<String>,
    /// Put before the person's own arguments.
    #[serde(default)]
    pub argv: Vec<String>,
}

/// What the shim asks of the system.
pub trait World {
    fn var(&self, name: &str) -> Option<String>;
    /// The real `bin` further down PATH (never the shim's own folder).
    fn find(&self, bin: &str) -> Option<PathBuf>;
    /// A path with links resolved (as `readlink -f`), or itself.
    fn resolve(&self, p: &Path) -> PathBuf;
    /// `<exe> cli plugin-gen <root>`'s answer: the scope's `argv.json`.
    fn plugin_gen(&self, src: &SetSource) -> Option<PathBuf>;
    fn read(&self, p: &Path) -> Option<String>;
    /// Variable → value from `<exe> cli secret <args…> --json`; empty on any failure.
    fn secrets(&self, exe: &Path, args: &[&str]) -> BTreeMap<String, String>;
}

/// What to run.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    Run {
        program: PathBuf,
        args: Vec<String>,
        /// Set in the child, in order (a later one wins).
        env: Vec<(String, String)>,
    },
    NotFound(String),
}

/// A flag the shim may pass: `--[a-z-]+`.
fn flag_ok(s: &str) -> bool {
    s.len() > 2 && s.starts_with("--") && s[2..].bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
}

/// A variable name the shim may set.
fn var_ok(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

struct Env<'a> {
    w: &'a dyn World,
    set: Vec<(String, String)>,
}

impl Env<'_> {
    fn get(&self, k: &str) -> Option<String> {
        match self.set.iter().rev().find(|(n, _)| n == k) {
            Some((_, v)) => Some(v.clone()),
            None => self.w.var(k),
        }
    }
    fn put(&mut self, k: &str, v: &str) {
        if var_ok(k) {
            self.set.push((k.to_string(), v.to_string()));
        }
    }
}

/// What the shim runs for `args` (the person's arguments, without argv[0]).
pub fn plan(spec: &Spec, args: Vec<String>, w: &dyn World) -> Plan {
    let mut env = Env { w, set: vec![] };
    if let Some(a) = &spec.agent_env {
        for (k, v) in w.secrets(&a.exe, &["agent-env", "--json", &a.plugin]) {
            env.put(&k, &v);
        }
    }
    for (k, v) in &spec.env {
        env.put(k, v);
    }
    if let Some(exe) = &spec.opener {
        let mut a = vec!["open-url".into(), "--program".into(), spec.bin.clone(), "--".into()];
        a.extend(args);
        return Plan::Run {
            program: exe.clone(),
            args: a,
            env: env.set,
        };
    }
    let Some(real) = w.find(&spec.bin) else {
        return Plan::NotFound(spec.bin.clone());
    };
    let untouched = |env: Env| Plan::Run {
        program: real.clone(),
        args: args.clone(),
        env: env.set,
    };
    if args.first().is_some_and(|a| spec.passthrough.contains(a)) {
        return untouched(env);
    }
    if !spec.target_contains.is_empty() {
        let at = w.resolve(&real).to_string_lossy().replace('\\', "/");
        if !at.contains(&spec.target_contains.replace('\\', "/")) {
            return untouched(env);
        }
    }
    // The plugin set: its variables, secrets and arguments.
    let mut settings = None;
    let mut set_argv = vec![];
    if let Some(src) = &spec.set {
        let file = w
            .plugin_gen(src)
            .and_then(|p| w.read(&p))
            .and_then(|t| serde_json::from_str::<ArgvFile>(&t).ok());
        if let Some(f) = file {
            for (k, v) in &f.env {
                env.put(k, v);
            }
            if let Some(a) = &f.addon_env {
                let a = a.to_string_lossy();
                for (k, v) in w.secrets(&src.exe, &["addon-env", "--json", &a]) {
                    env.put(&k, &v);
                }
            }
            settings = f.hook_settings;
            set_argv = f.argv;
        }
    }
    let mut out = vec![];
    if let Some(f) = &spec.files {
        if let Some(dir) = env.get("TMUXEDO_FILES_DIR").filter(|d| !d.is_empty()) {
            if let Some(flag) = f.add_dir.as_deref().filter(|f| flag_ok(f)) {
                out.push(flag.to_string());
                out.push(dir);
            }
            if let Some(flag) = f.instructions.as_deref().filter(|f| flag_ok(f)) {
                let root = env.get("TMUXEDO_FILES_ROOT").unwrap_or_default();
                out.push(flag.to_string());
                out.push(
                    Path::new(&root)
                        .join(&f.instructions_file)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    for word in &spec.prepend {
        out.push(match word {
            Word::Plain(s) => s.clone(),
            Word::HookSettings { hook_settings } => settings.clone().unwrap_or_else(|| hook_settings.clone()),
        });
    }
    out.extend(set_argv);
    out.extend(args.iter().cloned());
    if let Some(j) = &spec.join_prompt {
        out = join_prompt(j, out, &|p| w.read(Path::new(p)));
    }
    Plan::Run {
        program: real,
        args: out,
        env: env.set,
    }
}

/// Every `text` / `file` flag (also `--flag=value`, never after `--`)
/// becomes part of one `text` flag at the front, joined by a blank line in
/// the order given. A file that cannot be read keeps its flag. Unchanged
/// when a flag is not `--[a-z-]+` or both are the same. (The Unix shim's
/// `JoinPrompt::shell_fragment`, word for word.)
pub fn join_prompt(j: &JoinPrompt, args: Vec<String>, read: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let (t, f) = (j.text.as_str(), j.file.as_str());
    if !flag_ok(t) || !flag_ok(f) || t == f {
        return args;
    }
    #[derive(PartialEq)]
    enum Want {
        None,
        File,
        Text,
    }
    let mut parts: Vec<String> = vec![];
    let mut want = Want::None;
    let mut ended = false;
    let mut out = vec![];
    for mut a in args {
        if want == Want::None && !ended {
            if a == "--" {
                ended = true;
            } else if a == f {
                want = Want::File;
                continue;
            } else if a == t {
                want = Want::Text;
                continue;
            } else if let Some(v) = a.strip_prefix(f).and_then(|r| r.strip_prefix('=')) {
                want = Want::File;
                a = v.to_string();
            } else if let Some(v) = a.strip_prefix(t).and_then(|r| r.strip_prefix('=')) {
                want = Want::Text;
                a = v.to_string();
            }
        }
        if want == Want::File {
            match read(&a) {
                // As `$(cat …)`: trailing newlines dropped.
                Some(text) => {
                    want = Want::Text;
                    a = text.trim_end_matches('\n').to_string();
                }
                None => {
                    out.push(f.to_string());
                    out.push(a);
                    want = Want::None;
                    continue;
                }
            }
        }
        if want == Want::Text {
            parts.push(a);
            want = Want::None;
            continue;
        }
        out.push(a);
    }
    match want {
        Want::File => out.push(f.to_string()),
        Want::Text => out.push(t.to_string()),
        Want::None => {}
    }
    if !parts.is_empty() {
        out.splice(0..0, [t.to_string(), parts.join("\n\n")]);
    }
    out
}

/// The names `bin` may have on disk: itself when it already ends in one of
/// `pathext`, then `bin` plus each (`PATHEXT` order; `.COM;.EXE;.BAT;.CMD`
/// when unset).
pub fn candidates(bin: &str, pathext: Option<&str>) -> Vec<String> {
    let exts: Vec<String> = pathext
        .filter(|p| !p.trim().is_empty())
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| e.starts_with('.') && e.len() > 1 && !e.contains(['/', '\\']))
        .collect();
    let lower = bin.to_ascii_lowercase();
    let mut out = vec![];
    if exts.iter().any(|e| lower.ends_with(e.as_str())) {
        out.push(bin.to_string());
    }
    out.extend(exts.iter().map(|e| format!("{bin}{e}")));
    out
}

/// The folders of a `PATH` value (`;`-separated on Windows, quotes around
/// an entry dropped, empty entries skipped).
pub fn path_dirs(path: &str, sep: char) -> Vec<PathBuf> {
    path.split(sep)
        .map(|d| d.trim().trim_matches('"'))
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Two folder names the same, as Windows compares them (case-insensitive,
/// either slash, no trailing one, no `\\?\` prefix).
pub fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\");
        let s = s.strip_prefix("\\\\?\\").unwrap_or(&s).to_string();
        s.trim_end_matches('\\').to_lowercase()
    };
    norm(a) == norm(b)
}

/// The shim's name from its own path: the file name without `.exe`.
pub fn own_name(exe: &Path) -> Option<String> {
    let name = exe.to_str()?.rsplit(['/', '\\']).next().filter(|n| !n.is_empty())?;
    let lower = name.to_ascii_lowercase();
    Some(match lower.strip_suffix(".exe") {
        Some(_) => name[..name.len() - 4].to_string(),
        None => name.to_string(),
    })
}

#[cfg(test)]
mod tests;
