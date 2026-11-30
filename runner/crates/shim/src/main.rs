//! `tmuxedo-shim`: see the library's documentation. This file is the
//! system side: the environment, `PATH`, the runner's answers, and running
//! the real program with its exit code passed through.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tmuxedo_shim::{candidates, path_dirs, plan, same_dir, spec_name, Plan, SetSource, Spec, World};

#[cfg(windows)]
const PATH_SEP: char = ';';
#[cfg(not(windows))]
const PATH_SEP: char = ':';

struct System {
    shim_dir: PathBuf,
}

/// A path as `canonicalize` gives it, without the `\\?\` prefix.
fn canonical(p: &Path) -> PathBuf {
    let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = c.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => c,
    }
}

impl World for System {
    fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn find(&self, bin: &str) -> Option<PathBuf> {
        let path = std::env::var("PATH").unwrap_or_default();
        let own = canonical(&self.shim_dir);
        #[cfg(windows)]
        let names = candidates(bin, std::env::var("PATHEXT").ok().as_deref());
        #[cfg(not(windows))]
        let names = {
            let _ = candidates;
            vec![bin.to_string()]
        };
        for dir in path_dirs(&path, PATH_SEP) {
            if same_dir(&canonical(&dir), &own) {
                continue;
            }
            for n in &names {
                let p = dir.join(n);
                if runnable(&p) {
                    return Some(p);
                }
            }
        }
        None
    }

    fn resolve(&self, p: &Path) -> PathBuf {
        canonical(p)
    }

    fn plugin_gen(&self, src: &SetSource) -> Option<PathBuf> {
        let out = Command::new(&src.exe)
            .args(["cli", "plugin-gen"])
            .arg(&src.root)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let s = String::from_utf8(out.stdout).ok()?;
        let s = s.trim();
        (out.status.success() && !s.is_empty()).then(|| PathBuf::from(s))
    }

    fn read(&self, p: &Path) -> Option<String> {
        std::fs::read_to_string(p).ok()
    }

    fn secrets(&self, exe: &Path, args: &[&str]) -> BTreeMap<String, String> {
        let out = Command::new(exe)
            .args(["cli", "secret"])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output();
        out.ok()
            .filter(|o| o.status.success())
            .and_then(|o| serde_json::from_slice(&o.stdout).ok())
            .unwrap_or_default()
    }
}

#[cfg(windows)]
fn runnable(p: &Path) -> bool {
    p.is_file()
}

#[cfg(unix)]
fn runnable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let Some(exe) = std::env::current_exe().ok() else {
        eprintln!("tmuxedo: the shim cannot find itself");
        return 127;
    };
    let Some((name, dir)) = tmuxedo_shim::own_name(&exe).zip(exe.parent().map(Path::to_path_buf)) else {
        eprintln!("tmuxedo: the shim cannot find itself");
        return 127;
    };
    let file = dir.join(spec_name(&name));
    let spec: Spec = match std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
    {
        Some(s) => s,
        None => {
            eprintln!("tmuxedo: {name}: no shim settings ({})", file.display());
            return 127;
        }
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    match plan(&spec, args, &System { shim_dir: dir }) {
        Plan::NotFound(bin) => {
            eprintln!("tmuxedo: {bin} is not installed (not found on PATH)");
            127
        }
        Plan::Run { program, args, env } => start(&program, &args, &env),
    }
}

#[cfg(unix)]
fn start(program: &Path, args: &[String], env: &[(String, String)]) -> i32 {
    use std::os::unix::process::CommandExt;
    let mut c = Command::new(program);
    c.args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    let e = c.exec();
    eprintln!("tmuxedo: {}: {e}", program.display());
    126
}

/// No `exec` on Windows: the shim waits and passes the exit code on. The
/// real program shares the console and gets Ctrl+C itself; the shim ignores
/// it so it is not gone before its child.
#[cfg(windows)]
fn start(program: &Path, args: &[String], env: &[(String, String)]) -> i32 {
    // SAFETY: a null handler with TRUE: this process ignores Ctrl+C.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 1);
    }
    let mut c = Command::new(program);
    c.args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    match c.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            // A batch file whose arguments cannot be passed safely is refused
            // by the standard library rather than run.
            eprintln!("tmuxedo: {}: {e}", program.display());
            126
        }
    }
}
