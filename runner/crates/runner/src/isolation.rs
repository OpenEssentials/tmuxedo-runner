//! Isolation for headless tasks, command and agent (docs/design/headless-tasks.md
//! "isolation per policy"): a separate OS user or a container, each only if
//! the machine's owner described it in runner.toml as a wrapper argv template:
//!
//! ```toml
//! [isolation.user]
//! wrapper = ["/usr/bin/sudo", "-n", "-u", "tmuxedo-task", "--preserve-env={secret}", "--"]
//! ```
//!
//! The task runs as `wrapper ++ argv`, never through a shell. A template is
//! checked once at startup; a bad one is logged and not offered. An agent task
//! runs its agent CLI the same way, with the `{secret}` word repeated once per
//! variable the runner sets for the agent (its chat id, the runner's socket, its
//! login): without those its hooks and login would not be the ones checked here.

use crate::api::{err, ApiErr};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Modes a task may ask for. `vm` is designed, not built.
pub const MODES: &[&str] = &["none", "user", "container", "vm"];
/// Modes an owner can configure.
const CONFIGURABLE: &[&str] = &["user", "container"];
const MAX_ELEMENTS: usize = 64;
const MAX_ELEMENT_BYTES: usize = 1024;
/// A wrapper must not be a shell: it would read the task's words as a script.
const SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "mksh", "fish", "csh", "tcsh", "busybox",
];
/// Characters that only mean something to a shell; a template holding one leans on a shell somewhere.
const SHELL_OPERATORS: &[char] = &[';', '&', '|', '`', '$', '<', '>'];
/// Characters a folder must not hold to be put in a template as `{cwd}` (podman reads `:` and `,`).
const CWD_REFUSED: &[char] = &[
    ':', ',', ';', '&', '|', '$', '\'', '"', '`', '\\', '*', '?', '[', ']', '(', ')', '{', '}', '<', '>', '!', '~',
    '#', '=',
];

/// `[isolation.<mode>]` in runner.toml.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeConfig {
    pub wrapper: Vec<String>,
}

/// The modes this machine offers, checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Isolation {
    modes: BTreeMap<String, Vec<String>>,
}

/// Check a wrapper template's words (not the file system).
pub fn check_template(w: &[String]) -> Result<(), String> {
    if w.is_empty() || w.len() > MAX_ELEMENTS {
        return Err(format!("wrapper must have 1 to {MAX_ELEMENTS} words"));
    }
    for e in w {
        if e.is_empty() || e.len() > MAX_ELEMENT_BYTES {
            return Err(format!("each wrapper word is 1 to {MAX_ELEMENT_BYTES} bytes"));
        }
        if e.chars().any(char::is_control) {
            return Err("a wrapper word holds a control character".into());
        }
        if let Some(c) = e.chars().find(|c| SHELL_OPERATORS.contains(c)) {
            return Err(format!("{e:?} holds {c:?}: the wrapper runs without a shell"));
        }
        // Only {cwd} and {secret} are known; a {secret} word holds nothing else of note.
        let mut rest = e.as_str();
        while let Some(i) = rest.find('{') {
            let tail = &rest[i..];
            let ph = ["{cwd}", "{secret}"].into_iter().find(|p| tail.starts_with(p));
            let Some(ph) = ph else {
                return Err(format!("{e:?}: only {{cwd}} and {{secret}} may be filled in"));
            };
            rest = &tail[ph.len()..];
        }
        if rest.contains('}') || e.matches('}').count() != e.matches('{').count() {
            return Err(format!("{e:?}: unbalanced braces"));
        }
        if e.contains("{secret}") && (e.matches("{secret}").count() > 1 || e.contains("{cwd}")) {
            return Err(format!("{e:?}: a {{secret}} word names one secret and nothing else"));
        }
    }
    let program = &w[0];
    if !program.starts_with('/') || program.contains('{') {
        return Err("the wrapper's program must be an absolute path".into());
    }
    let base = program.rsplit('/').next().unwrap_or("");
    if SHELLS.contains(&base) {
        return Err(format!(
            "{program} is a shell; name the wrapper itself (sudo, podman, …)"
        ));
    }
    Ok(())
}

/// Check a template and that its program is an executable file (resolved) that is not a shell.
pub fn check_wrapper(w: &[String]) -> Result<(), String> {
    check_template(w)?;
    let real = std::fs::canonicalize(&w[0]).map_err(|e| format!("{}: {e}", w[0]))?;
    std::fs::metadata(&real).map_err(|e| format!("{}: {e}", w[0]))?;
    if !crate::platform::executable_file(&real) {
        return Err(format!("{} is not an executable file", w[0]));
    }
    let base = real.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if SHELLS.contains(&base) {
        return Err(format!("{} is a shell", w[0]));
    }
    Ok(())
}

impl Isolation {
    /// From runner.toml's `[isolation.*]`: unknown or bad modes are logged and left out.
    pub fn from_config(cfg: &BTreeMap<String, ModeConfig>) -> Isolation {
        let mut modes = BTreeMap::new();
        for (name, m) in cfg {
            if !CONFIGURABLE.contains(&name.as_str()) {
                crate::log!("isolation: [isolation.{name}] ignored (modes: user, container)");
                continue;
            }
            match check_wrapper(&m.wrapper) {
                Ok(()) => {
                    modes.insert(name.clone(), m.wrapper.clone());
                }
                Err(why) => crate::log!("isolation: [isolation.{name}] not offered: {why}"),
            }
        }
        Isolation { modes }
    }

    /// The modes offered, for the hello (`none` is implied).
    pub fn offered(&self) -> Vec<String> {
        self.modes.keys().cloned().collect()
    }

    /// Check task.start's `isolation` for this machine and task (before anything is made).
    pub fn check(&self, mode: &str, agent: bool, secrets: bool) -> Result<(), ApiErr> {
        if !MODES.contains(&mode) {
            return Err(err("invalid_params", "isolation must be none, user or container"));
        }
        if mode == "none" {
            return Ok(());
        }
        let Some(w) = self.modes.get(mode) else {
            return Err(err(
                "isolation_unavailable",
                format!("this machine's owner has not set up {mode} isolation"),
            ));
        };
        // An agent needs its own variables passed on (its hooks find the runner by them).
        if agent && !w.iter().any(|e| e.contains("{secret}")) {
            return Err(err(
                "isolation_unavailable",
                format!("this machine's {mode} isolation does not pass the agent's variables on"),
            ));
        }
        if secrets && !w.iter().any(|e| e.contains("{secret}")) {
            return Err(err(
                "isolation_unavailable",
                format!("this machine's {mode} isolation does not pass secrets on"),
            ));
        }
        Ok(())
    }

    /// The argv a task runs as: the mode's wrapper, filled in, then the task's own argv.
    pub fn wrap(&self, mode: &str, cwd: &Path, secrets: &[String], argv: Vec<String>) -> Result<Vec<String>, ApiErr> {
        if mode == "none" {
            return Ok(argv);
        }
        let w = self
            .modes
            .get(mode)
            .ok_or_else(|| err("isolation_unavailable", format!("no {mode} isolation here")))?;
        let cwd = cwd.to_str().unwrap_or("");
        let mut out = Vec::with_capacity(w.len() + argv.len() + secrets.len());
        for e in w {
            if e.contains("{cwd}")
                && (cwd.is_empty()
                    || cwd
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control() || CWD_REFUSED.contains(&c)))
            {
                return Err(err(
                    "invalid_params",
                    "the task's folder holds a character this machine's isolation cannot pass on",
                ));
            }
            if e.contains("{secret}") {
                for s in secrets {
                    if !crate::launch_config::valid_env_name(s) {
                        return Err(err("invalid_params", format!("{s} is not a secret name")));
                    }
                    out.push(e.replace("{secret}", s));
                }
            } else {
                out.push(e.replace("{cwd}", cwd));
            }
        }
        out.extend(argv);
        Ok(out)
    }

    #[cfg(test)]
    pub fn for_test(modes: &[(&str, &[&str])]) -> Isolation {
        Isolation {
            modes: modes
                .iter()
                .map(|(n, w)| (n.to_string(), w.iter().map(|s| s.to_string()).collect()))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn templates_are_plain_argv_without_a_shell() {
        assert!(check_template(&v(&[
            "/usr/bin/sudo",
            "-n",
            "-u",
            "task",
            "--preserve-env={secret}",
            "--"
        ]))
        .is_ok());
        assert!(check_template(&v(&[
            "/usr/bin/podman",
            "run",
            "--rm",
            "-v",
            "{cwd}:{cwd}:Z",
            "-w",
            "{cwd}",
            "--env={secret}",
            "img"
        ]))
        .is_ok());
        for bad in [
            v(&[]),
            v(&["sudo", "-u", "x"]),
            v(&["/bin/sh", "-c"]),
            v(&["/usr/bin/bash"]),
            v(&["/usr/bin/sudo", "-u", "x", "sh", "-c", "$0 \"$@\""]),
            v(&["/usr/bin/sudo", "a;b"]),
            v(&["/usr/bin/sudo", "a && b"]),
            v(&["/usr/bin/sudo", "`id`"]),
            v(&["/usr/bin/sudo", "x>y"]),
            v(&["/usr/bin/sudo", "a\nb"]),
            v(&["/usr/bin/sudo", "{home}"]),
            v(&["/usr/bin/sudo", "{cwd"]),
            v(&["/usr/bin/sudo", "cwd}"]),
            v(&["/usr/bin/sudo", "{secret}={secret}"]),
            v(&["/usr/bin/sudo", "{secret}{cwd}"]),
            v(&["{cwd}/run"]),
            v(&["/usr/bin/sudo", ""]),
        ] {
            assert!(check_template(&bad).is_err(), "{bad:?}");
        }
        assert!(check_template(&vec!["/usr/bin/x".to_string(); 65]).is_err());
    }

    #[test]
    fn a_wrapper_is_an_executable_file_and_not_a_shell_behind_a_link() {
        let d = tempfile::tempdir().unwrap();
        let wrap = d.path().join("wrap");
        std::fs::write(&wrap, "#!/bin/sh\nexec \"$@\"\n").unwrap();
        let s = |p: &Path| p.to_string_lossy().into_owned();
        assert!(check_wrapper(&[s(&wrap)]).is_err(), "not executable");
        crate::platform::set_mode(&wrap, 0o755).unwrap();
        assert!(check_wrapper(&[s(&wrap)]).is_ok());
        assert!(check_wrapper(&[s(&d.path().join("missing"))]).is_err());
        assert!(check_wrapper(&[s(d.path())]).is_err(), "a folder");
        let sh = d.path().join("bash");
        std::fs::write(&sh, "").unwrap();
        crate::platform::set_mode(&sh, 0o755).unwrap();
        let link = d.path().join("innocent");
        crate::platform::fs::symlink(&sh, &link).unwrap();
        assert!(check_wrapper(&[s(&link)]).is_err(), "a shell behind a link");
    }

    #[test]
    fn only_configured_valid_modes_are_offered() {
        let d = tempfile::tempdir().unwrap();
        let wrap = d.path().join("wrap");
        std::fs::write(&wrap, "").unwrap();
        crate::platform::set_mode(&wrap, 0o755).unwrap();
        let w = wrap.to_string_lossy().into_owned();
        let toml = format!("[user]\nwrapper=['{w}','--']\n[container]\nwrapper=['{w}','a;b']\n[vm]\nwrapper=['{w}']\n");
        let cfg: BTreeMap<String, ModeConfig> = toml::from_str(&toml).unwrap();
        let iso = Isolation::from_config(&cfg);
        assert_eq!(iso.offered(), vec!["user".to_string()]);
        assert!(toml::from_str::<BTreeMap<String, ModeConfig>>("[user]\nwrapper=['/x']\nshell=true").is_err());
    }

    #[test]
    fn a_task_asking_for_a_mode_not_offered_is_refused() {
        let iso = Isolation::for_test(&[("user", &["/usr/bin/sudo", "-n", "-u", "t", "--"])]);
        let code = |r: Result<(), ApiErr>| r.err().map(|e| e.code.to_string());
        assert_eq!(code(iso.check("none", true, true)), None);
        assert_eq!(code(iso.check("user", false, false)), None);
        assert_eq!(
            code(iso.check("container", false, false)).as_deref(),
            Some("isolation_unavailable")
        );
        assert_eq!(
            code(iso.check("vm", false, false)).as_deref(),
            Some("isolation_unavailable")
        );
        // An agent task needs a template that passes its variables on.
        assert_eq!(
            code(iso.check("user", true, false)).as_deref(),
            Some("isolation_unavailable")
        );
        let passes = Isolation::for_test(&[("user", &["/usr/bin/sudo", "--preserve-env={secret}", "--"])]);
        assert_eq!(code(passes.check("user", true, false)), None);
        assert_eq!(
            code(iso.check("user", false, true)).as_deref(),
            Some("isolation_unavailable"),
            "no {{secret}}"
        );
        assert_eq!(code(iso.check("root", false, false)).as_deref(), Some("invalid_params"));
    }

    #[test]
    fn wrapping_fills_the_folder_and_one_word_per_secret() {
        let iso = Isolation::for_test(&[
            (
                "user",
                &["/usr/bin/sudo", "-n", "-u", "t", "--preserve-env={secret}", "--"],
            ),
            (
                "container",
                &[
                    "/usr/bin/podman",
                    "run",
                    "-v",
                    "{cwd}:{cwd}",
                    "-w",
                    "{cwd}",
                    "--env={secret}",
                    "img",
                ],
            ),
        ]);
        let argv = v(&["/usr/bin/make", "test; rm -rf /"]);
        let out = iso
            .wrap("user", Path::new("/w/p"), &v(&["A", "B_2"]), argv.clone())
            .unwrap();
        assert_eq!(
            out,
            v(&[
                "/usr/bin/sudo",
                "-n",
                "-u",
                "t",
                "--preserve-env=A",
                "--preserve-env=B_2",
                "--",
                "/usr/bin/make",
                "test; rm -rf /"
            ])
        );
        let out = iso.wrap("container", Path::new("/w/p"), &[], argv.clone()).unwrap();
        assert_eq!(
            out,
            v(&[
                "/usr/bin/podman",
                "run",
                "-v",
                "/w/p:/w/p",
                "-w",
                "/w/p",
                "img",
                "/usr/bin/make",
                "test; rm -rf /"
            ])
        );
        assert_eq!(iso.wrap("none", Path::new("/w/p"), &[], argv.clone()).unwrap(), argv);
        for bad in ["/w/a:b", "/w/a,ro", "/w/a b", "/w/$(id)", "/w/a\nb", "/w/`x`"] {
            let e = iso.wrap("container", Path::new(bad), &[], argv.clone()).unwrap_err();
            assert_eq!(e.code, "invalid_params", "{bad}");
        }
        // The user template has no {cwd}: any folder the roots allow is fine.
        assert!(iso.wrap("user", Path::new("/w/a b"), &[], argv.clone()).is_ok());
        assert_eq!(
            iso.wrap("user", Path::new("/w"), &v(&["X;Y"]), argv).unwrap_err().code,
            "invalid_params"
        );
    }
}
