//! `[telemetry]` in a plugin manifest (docs/design/setup-profiles.md §10,
//! `telemetryEnv`): the env that turns the agent CLI's OpenTelemetry export
//! on and points it at the runner's token-less relay. The names are the CLI's
//! own, so the runner never hard-codes them; it only fills the placeholders.
//! [`TelemetrySection::launch_env`] is what the shims and chats set while a
//! setup profile has telemetry (crate::usage::relay_daemon).

use super::manifest::Manifest;
use super::manifest_usage::env_name_ok;
use crate::usage::relay::SIGNALS;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A plugin with `[telemetry]` declares this, so a runner that does not know
/// the table refuses it (`unknown capability`) instead of ignoring it.
pub const TELEMETRY_CAPABILITY: &str = "telemetry.env";
/// The placeholders a `[telemetry]` value may hold.
pub const TELEMETRY_PLACEHOLDERS: &[&str] = &["{relay.endpoint}", "{telemetry.resource}"];
/// The profile's `telemetry.options` (packages/protocol/src/profiles.ts).
pub const TELEMETRY_OPTIONS: &[&str] = &["logPrompts", "logToolDetails"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetrySection {
    /// Set whenever telemetry is on.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Signal (`metrics`, `logs`, `traces`) → env set when the profile asks for it.
    #[serde(default)]
    pub signals: BTreeMap<String, BTreeMap<String, String>>,
    /// Profile option (`logPrompts`, …) → env set when the option is true.
    #[serde(default)]
    pub options: BTreeMap<String, BTreeMap<String, String>>,
}

/// What a setup profile's `telemetry` block asks of the agents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelemetryLaunch {
    /// The relay's base URL (the exporter adds `/v1/<signal>`).
    pub endpoint: String,
    pub signals: BTreeSet<String>,
    /// The options set to true.
    pub options: BTreeSet<String>,
    /// OTLP resource attributes.
    pub resource: BTreeMap<String, String>,
}

/// An `OTEL_RESOURCE_ATTRIBUTES` value: `%`, `,`, `=`, `;`, quotes, backslash,
/// spaces and anything outside printable ASCII are percent-encoded.
fn attr_value(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'%' | b',' | b'=' | b';' | b'"' | b'\\' => format!("%{b:02X}"),
            0x21..=0x7e => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The env name of OTLP resource attributes.
pub const RESOURCE_ATTRS_ENV: &str = "OTEL_RESOURCE_ATTRIBUTES";

/// `existing` (an [`RESOURCE_ATTRS_ENV`] value) with `set` in it: a key in
/// `set` replaces the existing one, every other entry stays as written.
pub fn merge_resource_attrs<'a>(existing: &str, set: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let set: Vec<(&str, &str)> = set.collect();
    let keeps = |e: &&str| {
        let key = e.split_once('=').map_or(*e, |(k, _)| k).trim();
        !e.trim().is_empty() && !set.iter().any(|(k, _)| *k == key)
    };
    existing
        .split(',')
        .filter(keeps)
        .map(str::to_owned)
        .chain(set.iter().map(|(k, v)| format!("{k}={}", attr_value(v))))
        .collect::<Vec<_>>()
        .join(",")
}

impl TelemetrySection {
    /// The agent env for `t`: `env`, then each asked-for signal's, then each
    /// true option's, with the placeholders filled in. A value left empty (no
    /// resource attributes) is not set.
    pub fn launch_env(&self, t: &TelemetryLaunch) -> BTreeMap<String, String> {
        let resource = t
            .resource
            .iter()
            .map(|(k, v)| format!("{k}={}", attr_value(v)))
            .collect::<Vec<_>>()
            .join(",");
        std::iter::once(&self.env)
            .chain(t.signals.iter().filter_map(|s| self.signals.get(s)))
            .chain(t.options.iter().filter_map(|o| self.options.get(o)))
            .flatten()
            .map(|(k, v)| {
                let v = v
                    .replace("{relay.endpoint}", &t.endpoint)
                    .replace("{telemetry.resource}", &resource);
                (k.clone(), v)
            })
            .filter(|(_, v)| !v.is_empty())
            .collect()
    }
}

fn check_env(w: &str, m: &BTreeMap<String, String>, e: &mut Vec<String>) {
    for (k, v) in m {
        if !env_name_ok(k) {
            e.push(format!("{w}: {k:?} is not an env name"));
        } else if k == "PATH" || k.starts_with("TMUXEDO_") || k.starts_with("AIMUX_") {
            e.push(format!("{w}: {k} is the runner's own"));
        }
        let rest = TELEMETRY_PLACEHOLDERS
            .iter()
            .fold(v.clone(), |rest, p| rest.replace(p, ""));
        if rest.contains(['{', '}']) || v.len() > 256 || v.chars().any(char::is_control) {
            e.push(format!("{w}.{k}: plain text and {TELEMETRY_PLACEHOLDERS:?} only"));
        }
    }
}

impl Manifest {
    pub(super) fn lint_telemetry(&self, e: &mut Vec<String>) {
        let Some(t) = &self.telemetry else {
            if self.has(TELEMETRY_CAPABILITY) {
                e.push(format!("capability {TELEMETRY_CAPABILITY} needs [telemetry]"));
            }
            return;
        };
        if !self.has(TELEMETRY_CAPABILITY) {
            e.push(format!("[telemetry] needs capability {TELEMETRY_CAPABILITY}"));
        }
        if self.launch.is_none() && self.chat.is_none() {
            e.push("[telemetry] needs [launch] or [chat]: nothing would get its env".into());
        }
        if t.env.is_empty() {
            e.push("telemetry.env is required".into());
        }
        check_env("telemetry.env", &t.env, e);
        for (s, m) in &t.signals {
            if !SIGNALS.contains(&s.as_str()) {
                e.push(format!("telemetry.signals.{s}: not one of {SIGNALS:?}"));
            }
            check_env(&format!("telemetry.signals.{s}"), m, e);
        }
        for (o, m) in &t.options {
            if !TELEMETRY_OPTIONS.contains(&o.as_str()) {
                e.push(format!("telemetry.options.{o}: not one of {TELEMETRY_OPTIONS:?}"));
            }
            check_env(&format!("telemetry.options.{o}"), m, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEMO: &str = r#"
schema = 1
id = "demo"
name = "Demo"
version = "0.1.0"
contract = "1"
capabilities = ["launch.wrap", "telemetry.env"]
[agent]
labels = ["codex"]
binaries = ["codex"]
[launch]
shim = "codex"
"#;

    const SECTION: &str = r#"
[telemetry.env]
OTEL_EXPORTER_OTLP_ENDPOINT = "{relay.endpoint}"
OTEL_RESOURCE_ATTRIBUTES = "{telemetry.resource}"
[telemetry.signals.logs]
OTEL_LOGS_EXPORTER = "otlp"
[telemetry.options.logPrompts]
DEMO_LOG_PROMPTS = "1"
"#;

    fn lint(text: &str) -> String {
        Manifest::parse(text).unwrap().lint().join("\n")
    }

    #[test]
    fn a_plugin_declares_its_telemetry_env_proof_setup_profiles_telemetry_env_manifest() {
        // proof:setup-profiles/telemetry-env-manifest
        let m = Manifest::parse(&format!("{DEMO}{SECTION}")).unwrap();
        assert_eq!(m.lint(), Vec::<String>::new());
        let t = m.telemetry.unwrap();
        assert_eq!(t.env["OTEL_EXPORTER_OTLP_ENDPOINT"], "{relay.endpoint}");
        assert_eq!(t.signals["logs"]["OTEL_LOGS_EXPORTER"], "otlp");
        assert_eq!(t.options["logPrompts"]["DEMO_LOG_PROMPTS"], "1");
    }

    #[test]
    fn merged_resource_attrs_win_by_key_and_keep_the_rest() {
        let merged = merge_resource_attrs(
            "launcher=tmuxedo,team=a%2Cb,,flow",
            [("flow", "a b,c=d"), ("launcher", "x")].into_iter(),
        );
        assert_eq!(merged, "team=a%2Cb,flow=a%20b%2Cc%3Dd,launcher=x");
        assert_eq!(merge_resource_attrs("", [("flow", "f")].into_iter()), "flow=f");
    }

    #[test]
    fn an_unknown_field_is_refused_by_name() {
        let err = Manifest::parse(&format!("{DEMO}[telemetry]\nheaders = {{}}\n")).unwrap_err();
        assert!(err.contains("unknown field `headers`"), "{err}");
    }

    #[test]
    fn the_table_and_its_capability_go_together() {
        let no_cap = format!("{}{SECTION}", DEMO.replace(", \"telemetry.env\"", ""));
        assert!(lint(&no_cap).contains("[telemetry] needs capability telemetry.env"));
        assert!(lint(DEMO).contains("capability telemetry.env needs [telemetry]"));
    }

    #[test]
    fn lint_reports_every_problem() {
        let text = format!(
            "{}{}",
            DEMO.replace("[launch]\nshim = \"codex\"\n", ""),
            r#"
[telemetry]
signals = { profiles = { "bad name" = "1" } }
options = { logBodies = { TMUXEDO_PANE_ID = "{otlp.token}" } }
"#
        );
        let e = lint(&text);
        for want in [
            "nothing would get its env",
            "telemetry.env is required",
            "telemetry.signals.profiles: not one of",
            "\"bad name\" is not an env name",
            "telemetry.options.logBodies: not one of",
            "TMUXEDO_PANE_ID is the runner's own",
            "TMUXEDO_PANE_ID: plain text and",
        ] {
            assert!(e.contains(want), "missing {want:?} in:\n{e}");
        }
    }

    #[test]
    fn the_built_in_claude_plugin_declares_it() {
        let m = Manifest::parse(include_str!("../../plugins/claude/plugin.toml")).unwrap();
        assert_eq!(m.lint(), Vec::<String>::new());
        let t = m.telemetry.unwrap();
        assert_eq!(t.env["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
        assert_eq!(t.env["OTEL_EXPORTER_OTLP_ENDPOINT"], "{relay.endpoint}");
        for s in SIGNALS {
            assert!(t.signals.contains_key(*s), "{s}");
        }
        for o in TELEMETRY_OPTIONS {
            assert!(t.options.contains_key(*o), "{o}");
        }
    }
}
