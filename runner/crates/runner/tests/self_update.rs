//! Self-update under npm, as a real process (docs/design/runner-releases.md
//! "Self-update"): a binary inside an `@tmuxedo/runner-<platform>` package
//! refuses to update itself and says so in `version --json`, and a flag this
//! binary does not know is refused by name rather than ignored, so a caller
//! built for a newer runner fails loudly here.

#![cfg(unix)]

use serde_json::Value;
use std::path::Path;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_tmuxedo-runner");

fn version_json(bin: &Path) -> Value {
    let out = Command::new(bin).args(["version", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn npm_install_turns_self_update_off_proof_tmuxedo_runner_releases_selfupdate() {
    // proof:tmuxedo-runner-releases/selfupdate
    let plain = version_json(Path::new(BIN));
    assert_eq!(plain["selfUpdate"], "on");
    assert!(plain["features"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f == "npm-update-off"));

    let d = tempfile::tempdir().unwrap();
    let bin_dir = d
        .path()
        .join("lib/node_modules/@tmuxedo/runner/node_modules/@tmuxedo/runner-test/bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let npm_bin = bin_dir.join("tmuxedo-runner");
    std::fs::copy(BIN, &npm_bin).unwrap();
    let before = std::fs::read(&npm_bin).unwrap();

    assert_eq!(version_json(&npm_bin)["selfUpdate"], "npm");

    let out = Command::new(&npm_bin)
        .args(["update", "--server", "http://127.0.0.1:9"])
        .env("HOME", d.path())
        .output()
        .unwrap();
    assert!(!out.status.success(), "update must refuse under npm");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("npm update -g @tmuxedo/runner"), "{err}");
    assert_eq!(std::fs::read(&npm_bin).unwrap(), before, "npm's file is untouched");
}

#[test]
fn unknown_flags_are_refused_by_name() {
    // proof:tmuxedo-runner-releases/selfupdate
    for args in [
        &["version", "--json", "--self-update"][..],
        &["update", "--check", "--npm", "--server", "http://127.0.0.1:9"][..],
    ] {
        let out = Command::new(BIN).args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?} was accepted");
        let err = String::from_utf8_lossy(&out.stderr);
        let flag = args.iter().find(|a| ["--self-update", "--npm"].contains(a)).unwrap();
        assert!(err.contains(flag), "{args:?}: error does not name {flag}: {err}");
    }
}
