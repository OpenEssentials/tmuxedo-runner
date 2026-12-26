//! Live sources in a plugin manifest (docs/design/live-view.md §7): `kind =
//! "live-source"`, `[live] kinds = [...]` and the `live.*` capabilities.
//!
//! A live source supplies pictures and (with `live.input`) accepts input. It
//! is not an agent plugin: none of the agent sections apply. What the host
//! enforces at run time (no picture without a viewer or an agent grant, input
//! only while control is on, never one of tmuxedo's own windows) is in
//! `crate::live_source`; this file is the manifest half.

use super::manifest::Manifest;
use serde::{Deserialize, Serialize};

/// Plugin kinds (`kind`); a manifest without one is an `agent`.
pub const PLUGIN_KINDS: &[&str] = &["agent", "live-source"];

/// Take pictures of the sources it lists. Every live source needs it.
pub const LIVE_CAPTURE: &str = "live.capture";
/// Accept pointer, key, text and scroll input. Without it the host never
/// passes input on, and nobody can take control of its streams.
pub const LIVE_INPUT: &str = "live.input";
/// Device actions (boot, install, erase, the §5.3 menu). Built-in only in v1.
pub const LIVE_DEVICES: &str = "live.devices";
pub const LIVE_CAPABILITIES: &[&str] = &[LIVE_CAPTURE, LIVE_INPUT, LIVE_DEVICES];

/// Source kinds (`[live] kinds`), the `kind` of a `live.sources` entry.
pub const LIVE_KINDS: &[&str] = &["test", "window", "simulator", "emulator", "usb"];
/// The kinds that are devices (and so may have device actions).
pub const LIVE_DEVICE_KINDS: &[&str] = &["simulator", "emulator", "usb"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveSection {
    /// The source kinds this plugin lists ([`LIVE_KINDS`]). The host drops
    /// any source of another kind, and any whose id does not start with
    /// `<kind>:`.
    #[serde(default)]
    pub kinds: Vec<String>,
}

impl Manifest {
    pub fn is_live_source(&self) -> bool {
        self.kind() == "live-source"
    }

    /// Lint for `kind = "live-source"`.
    pub(super) fn lint_live(&self, e: &mut Vec<String>) {
        let Some(l) = &self.live else {
            e.push("a live source needs [live] kinds".into());
            return;
        };
        if l.kinds.is_empty() {
            e.push("live.kinds is empty".into());
        }
        for (i, k) in l.kinds.iter().enumerate() {
            if !LIVE_KINDS.contains(&k.as_str()) {
                e.push(format!("live.kinds {k:?} is not one of {LIVE_KINDS:?}"));
            }
            if l.kinds[..i].contains(k) {
                e.push(format!("live.kinds lists {k:?} twice"));
            }
        }
        if !self.has(LIVE_CAPTURE) {
            e.push("a live source needs capability live.capture".into());
        }
        if self.telemetry.is_some() {
            e.push("a live source has no [telemetry]".into());
        }
        if self.has(LIVE_DEVICES) && !l.kinds.iter().any(|k| LIVE_DEVICE_KINDS.contains(&k.as_str())) {
            e.push(format!(
                "capability live.devices needs a device kind in live.kinds ({LIVE_DEVICE_KINDS:?})"
            ));
        }
        for c in &self.capabilities {
            if !LIVE_CAPABILITIES.contains(&c.as_str()) && super::manifest::CAPABILITIES.contains(&c.as_str()) {
                e.push(format!("capability {c:?} is for agent plugins, not a live source"));
            }
        }
        let agent_parts = [
            (
                "[agent]",
                !self.agent.labels.is_empty() || !self.agent.binaries.is_empty(),
            ),
            ("[launch]", self.launch.is_some()),
            ("[generate]", !self.generate.is_empty()),
            ("[hooks]", self.hooks.is_some()),
            ("[permissions]", self.permissions.is_some()),
            ("[resume]", self.resume.is_some()),
            ("[auth]", self.auth.is_some()),
            ("[[actions]]", !self.actions.is_empty()),
            ("[chat]", self.chat.is_some()),
            ("[[ui]]", !self.ui.is_empty()),
            ("[skill]", self.skill.is_some()),
            ("[keystroke]", self.keystroke.is_some()),
            ("[multi_agent]", self.multi_agent.is_some()),
            ("[usage]", self.usage.is_some()),
            ("events", !self.events.is_empty()),
        ];
        for (name, present) in agent_parts {
            if present {
                e.push(format!("a live source has no {name} (that is for agent plugins)"));
            }
        }
    }

    /// Lint for an agent plugin: nothing live.
    pub(super) fn lint_not_live(&self, e: &mut Vec<String>) {
        for c in &self.capabilities {
            if LIVE_CAPABILITIES.contains(&c.as_str()) {
                e.push(format!("capability {c:?} needs kind = \"live-source\""));
            }
        }
        if self.live.is_some() {
            e.push("[live] needs kind = \"live-source\"".into());
        }
    }

    /// What this manifest may not do at `tier` (`builtin` | `curated` |
    /// `local`), on top of [`Manifest::lint`]. Live sources are built in only
    /// in v1 (live-view.md §2, §7): `live.devices` reaches the device itself
    /// (boot, install, erase) outside any stream, and the host has no
    /// out-of-process frame protocol for a third-party source yet.
    pub fn tier_refusals(&self, tier: &str) -> Vec<String> {
        let mut e = vec![];
        if tier == "builtin" || !self.is_live_source() {
            return e;
        }
        if self.has(LIVE_DEVICES) {
            e.push(
                "capability live.devices is built-in only in v1: device actions (boot, install, erase) act on the \
                 device itself, outside any stream"
                    .into(),
            );
        }
        e.push(format!(
            "live sources are built in only in v1: a {tier} live source cannot run (no out-of-process frame protocol yet)"
        ));
        e
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"
schema = 1
id = "window-share"
name = "Window share"
version = "1.0.0"
contract = "1"
kind = "live-source"
capabilities = ["live.capture", "live.input"]
[live]
kinds = ["window"]
"#;

    fn lint(text: &str) -> String {
        Manifest::parse(text).unwrap().lint().join("\n")
    }

    #[test]
    fn a_live_source_lints_clean_without_any_agent_section() {
        let m = Manifest::parse(SOURCE).unwrap();
        assert_eq!(m.lint(), Vec::<String>::new());
        assert!(m.is_live_source());
        assert_eq!(m.live.as_ref().unwrap().kinds, ["window"]);
        // A manifest without `kind` is an agent plugin, as before.
        assert_eq!(
            Manifest::parse("schema = 1\nid = 'x'\nname = 'X'\nversion = '1.0.0'")
                .unwrap()
                .kind(),
            "agent"
        );
    }

    #[test]
    fn live_source_refusals_say_why() {
        let e = lint(&SOURCE.replace("kind = \"live-source\"", "kind = \"gadget\""));
        assert!(e.contains("kind \"gadget\" is not one of"), "{e}");
        let e = lint(&SOURCE.replace(
            "[\"live.capture\", \"live.input\"]",
            "[\"live.input\", \"screen.read\"]",
        ));
        assert!(e.contains("needs capability live.capture"), "{e}");
        assert!(e.contains("\"screen.read\" is for agent plugins"), "{e}");
        let e = lint(&SOURCE.replace("[\"window\"]", "[\"window\", \"fax\", \"window\"]"));
        assert!(e.contains("live.kinds \"fax\" is not one of"), "{e}");
        assert!(e.contains("lists \"window\" twice"), "{e}");
        let e = lint(&SOURCE.replace("\"live.input\"]", "\"live.input\", \"live.devices\"]"));
        assert!(e.contains("live.devices needs a device kind"), "{e}");
        let e = lint(&SOURCE.replace("[live]\nkinds = [\"window\"]\n", ""));
        assert!(e.contains("needs [live] kinds"), "{e}");
        let e = lint(&(SOURCE.to_owned() + "[agent]\nlabels = [\"codex\"]\n[launch]\nshim = \"codex\"\n"));
        assert!(e.contains("has no [agent]") && e.contains("has no [launch]"), "{e}");
        // Unknown keys in [live] are refused (the section is parsed strictly).
        assert!(Manifest::parse(&(SOURCE.to_owned() + "record = true\n")).is_err());
    }

    #[test]
    fn an_agent_plugin_cannot_ask_for_live_capabilities() {
        let text = r#"
schema = 1
id = "demo"
name = "Demo"
version = "1.0.0"
contract = "1"
capabilities = ["live.capture"]
[agent]
labels = ["codex"]
[live]
kinds = ["window"]
"#;
        let e = lint(text);
        assert!(
            e.contains("capability \"live.capture\" needs kind = \"live-source\""),
            "{e}"
        );
        assert!(e.contains("[live] needs kind = \"live-source\""), "{e}");
    }

    #[test]
    fn live_devices_and_third_party_sources_are_refused_outside_built_in() {
        let dev = SOURCE
            .replace("[\"window\"]", "[\"simulator\"]")
            .replace("\"live.input\"]", "\"live.input\", \"live.devices\"]");
        let m = Manifest::parse(&dev).unwrap();
        assert_eq!(m.lint(), Vec::<String>::new());
        assert_eq!(m.tier_refusals("builtin"), Vec::<String>::new());
        for tier in ["curated", "local"] {
            let r = m.tier_refusals(tier);
            assert!(
                r[0].starts_with("capability live.devices is built-in only in v1"),
                "{r:?}"
            );
            assert!(r[1].contains("built in only in v1"), "{r:?}");
        }
        // Without live.devices only the v1 rule remains; agent plugins are untouched.
        assert_eq!(Manifest::parse(SOURCE).unwrap().tier_refusals("local").len(), 1);
        let agent = Manifest::parse("schema = 1\nid = 'x'\nname = 'X'\nversion = '1.0.0'").unwrap();
        assert!(agent.tier_refusals("local").is_empty());
    }
}
