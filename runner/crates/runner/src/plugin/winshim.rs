//! The Windows shims (docs/design/windows.md §9.3): `tmuxedo-shim.exe`
//! copied into the shim folder under each name it stands in for, and
//! `<name>.shim.json` beside it saying what the Unix script would. The file
//! work is plain and compiled everywhere, so it is unit-tested on Linux;
//! only the callers in `plugin/mod.rs` choose it on Windows.

use std::path::{Path, PathBuf};
use tmuxedo_shim::Spec;

/// The shim program shipped beside the runner.
pub const SHIM_EXE: &str = "tmuxedo-shim.exe";

/// Where the shim program is: beside the running runner.
pub fn shipped() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let p = exe.with_file_name(SHIM_EXE);
    if p.is_file() {
        Ok(p)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{SHIM_EXE} is not beside the runner ({})", p.display()),
        ))
    }
}

/// `<name>.shim.json` in `shim_dir`.
pub fn spec_path(shim_dir: &Path, name: &str) -> PathBuf {
    shim_dir.join(tmuxedo_shim::spec_name(name))
}

/// Write `<name>.shim.json` (atomically: a shim starting now reads the old
/// or the new one) and put the program in place as `<name>.exe`.
pub fn write(shim_dir: &Path, name: &str, spec: &Spec, program: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(shim_dir)?;
    write_spec(&spec_path(shim_dir, name), spec)?;
    install_program(program, &shim_dir.join(format!("{name}.exe")))
}

fn write_spec(path: &Path, spec: &Spec) -> std::io::Result<()> {
    let body = serde_json::to_vec_pretty(spec)?;
    if std::fs::read(path).is_ok_and(|b| b == body) {
        return Ok(());
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

/// Copy the shim program to `dst` unless it is already the same bytes. A
/// running program cannot be replaced on Windows, but it can be renamed:
/// the old copy is moved aside (`<name>.exe.old-<n>`, removed once nothing
/// runs it) and the new one renamed into place.
pub fn install_program(src: &Path, dst: &Path) -> std::io::Result<()> {
    let new = std::fs::read(src)?;
    if std::fs::read(dst).is_ok_and(|b| b == new) {
        return Ok(());
    }
    let tmp = dst.with_extension("exe.tmp");
    std::fs::write(&tmp, &new)?;
    if dst.exists() {
        let aside = (0..100)
            .map(|n| dst.with_extension(format!("exe.old-{n}")))
            .find(|p| !p.exists() || std::fs::remove_file(p).is_ok())
            .ok_or_else(|| std::io::Error::other("too many old shim copies in use"))?;
        std::fs::rename(dst, &aside)?;
        // Nothing runs it: gone now; else on a later install.
        let _ = std::fs::remove_file(&aside);
    }
    std::fs::rename(&tmp, dst)
}

/// Remove `<name>.exe` and its spec (a disabled plugin's agent runs unwrapped).
pub fn remove(shim_dir: &Path, name: &str) -> std::io::Result<()> {
    for p in [shim_dir.join(format!("{name}.exe")), spec_path(shim_dir, name)] {
        match std::fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// Turn the agent-env secrets on or off in a spec (crate::secrets::guard's
/// `patch_shim` for the Windows shim); true when it changed.
pub fn patch_agent_env(path: &Path, exe: &Path, plugin: &str, on: bool) -> std::io::Result<bool> {
    let Some(mut spec) = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Spec>(&t).ok())
    else {
        return Ok(false);
    };
    if spec.agent_env.is_some() == on {
        return Ok(false);
    }
    spec.agent_env = on.then(|| tmuxedo_shim::AgentEnv {
        exe: exe.to_path_buf(),
        plugin: plugin.to_string(),
    });
    write_spec(path, &spec)?;
    Ok(true)
}

/// A URL opener's spec: links go to the runner.
pub fn opener_spec(exe: &Path, name: &str) -> Spec {
    Spec {
        v: tmuxedo_shim::VERSION,
        bin: name.to_string(),
        opener: Some(exe.to_path_buf()),
        ..Spec::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_and_spec_are_written_replaced_and_removed() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("tmuxedo-shim.exe");
        std::fs::write(&src, b"v1").unwrap();
        let shim = d.path().join("shim");
        let spec = opener_spec(Path::new("/r/runner"), "xdg-open");
        write(&shim, "claude", &spec, &src).unwrap();
        assert_eq!(std::fs::read(shim.join("claude.exe")).unwrap(), b"v1");
        let back: Spec = serde_json::from_str(&std::fs::read_to_string(spec_path(&shim, "claude")).unwrap()).unwrap();
        assert_eq!(back, spec);

        // A new program replaces the old copy; nothing is left aside.
        std::fs::write(&src, b"v2").unwrap();
        write(&shim, "claude", &spec, &src).unwrap();
        assert_eq!(std::fs::read(shim.join("claude.exe")).unwrap(), b"v2");
        let mut names: Vec<String> = std::fs::read_dir(&shim)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["claude.exe", "claude.shim.json"]);

        remove(&shim, "claude").unwrap();
        remove(&shim, "claude").unwrap();
        assert_eq!(std::fs::read_dir(&shim).unwrap().count(), 0);
    }

    #[test]
    fn agent_env_is_patched_both_ways() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("claude.shim.json");
        assert!(
            !patch_agent_env(&p, Path::new("/r"), "claude", true).unwrap(),
            "no spec: nothing"
        );
        let spec = Spec {
            v: 1,
            bin: "claude".into(),
            ..Spec::default()
        };
        std::fs::write(&p, serde_json::to_vec(&spec).unwrap()).unwrap();
        assert!(patch_agent_env(&p, Path::new("/r"), "claude", true).unwrap());
        assert!(
            !patch_agent_env(&p, Path::new("/r"), "claude", true).unwrap(),
            "idempotent"
        );
        let back: Spec = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(back.agent_env.unwrap().plugin, "claude");
        assert!(patch_agent_env(&p, Path::new("/r"), "claude", false).unwrap());
        let back: Spec = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(back, spec);
    }
}
