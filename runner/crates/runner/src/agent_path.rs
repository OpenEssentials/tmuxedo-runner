//! Finding an agent CLI when the runner runs as a service.
//!
//! systemd --user and launchd start services with a bare PATH
//! (`/usr/local/bin:/usr/bin:/bin`), but agent CLIs install into the user's
//! own folders: `npm i -g` with a user prefix (`~/.npm-global/bin`), Claude's
//! installer and pipx (`~/.local/bin`), bun (`~/.bun/bin`). Two fixes, both
//! here:
//!
//! - [`service_path`]: the PATH `install-service` writes into the systemd
//!   units and LaunchAgents: the login shell's PATH, then the known install
//!   folders, then the PATH install-service ran with, then the system folders.
//! - [`find`]: where an agent CLI is looked for: the runner's PATH, then the
//!   login shell (`$SHELL -lc 'command -v <cli>'`), then the known install
//!   folders. When all three miss, [`NotFound::message`] says where it looked
//!   and how to fix it.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Folders under the home folder that agent CLIs install into.
pub const HOME_DIRS: &[&str] = &[
    ".local/bin",
    ".npm-global/bin",
    ".bun/bin",
    ".claude/local",
    ".volta/bin",
    ".deno/bin",
    ".cargo/bin",
];

/// Folders outside the home folder that package managers install into.
pub const SYSTEM_DIRS: &[&str] = &["/opt/homebrew/bin", "/home/linuxbrew/.linuxbrew/bin", "/snap/bin"];

/// What a service gets when nothing else is known; always at the end.
pub const BASE_PATH: &[&str] = &["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"];

/// How long the login shell may take to print its PATH or a `command -v`.
pub const SHELL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a login-shell answer is reused (a background list asks for every
/// plugin each time it is opened).
const SHELL_CACHE: Duration = Duration::from_secs(60);

/// The known install folders, in lookup order. None on Windows (its
/// installers put the CLIs on the user's PATH, which a logon task gets).
pub fn known_dirs(home: &Path) -> Vec<PathBuf> {
    if cfg!(windows) {
        return vec![];
    }
    HOME_DIRS
        .iter()
        .map(|d| home.join(d))
        .chain(SYSTEM_DIRS.iter().map(PathBuf::from))
        .collect()
}

/// An entry fit for a service's PATH: absolute, and nothing a unit file or
/// plist would have to escape beyond `%`/XML.
fn usable(d: &str) -> bool {
    d.starts_with('/') && !d.contains(['"', '\\', '\n', '\r', '$', '`'])
}

/// The PATH for the runner and holder services: `login` (the login shell's
/// PATH), the known install folders, `current` (the PATH install-service ran
/// with), then [`BASE_PATH`]; without duplicates, relative entries or the
/// `skip` folders (the agent shims, which must never shadow the real CLI).
pub fn service_path(login: Option<&str>, current: Option<&str>, home: &Path, skip: &[&Path]) -> String {
    let known: Vec<String> = known_dirs(home).iter().map(|d| d.display().to_string()).collect();
    let mut out: Vec<String> = vec![];
    let all = login
        .into_iter()
        .flat_map(|p| p.split(':'))
        .map(str::to_owned)
        .chain(known)
        .chain(current.into_iter().flat_map(|p| p.split(':')).map(str::to_owned))
        .chain(BASE_PATH.iter().map(|s| s.to_string()));
    for d in all {
        let d = d.trim_end_matches('/').to_string();
        let d = if d.is_empty() { "/".to_string() } else { d };
        if !usable(&d) || out.contains(&d) || skip.iter().any(|s| Path::new(&d) == *s) {
            continue;
        }
        out.push(d);
    }
    out.join(":")
}

/// The PATH a session the runner starts gets (`[sessions]` in runner.toml),
/// or None to leave the inherited one alone: `prepend`, then `current` (the
/// runner's PATH, its shims included, so nothing it found before is lost),
/// then for [`PathMode::Login`] the login shell's PATH, the known install
/// folders and [`BASE_PATH`]; without duplicates or entries a shell would
/// have to quote.
pub fn session_path(
    cfg: &crate::config::SessionsConfig,
    current: Option<&str>,
    login: Option<&str>,
    home: &Path,
) -> Option<String> {
    use crate::config::PathMode;
    if cfg.path == PathMode::Inherit && cfg.path_prepend.is_empty() {
        return None;
    }
    let known: Vec<String> = known_dirs(home).iter().map(|d| d.display().to_string()).collect();
    let mut all: Vec<String> = cfg.path_prepend.clone();
    all.extend(current.into_iter().flat_map(|p| p.split(':')).map(str::to_owned));
    if cfg.path == PathMode::Login {
        all.extend(login.into_iter().flat_map(|p| p.split(':')).map(str::to_owned));
        all.extend(known);
        all.extend(BASE_PATH.iter().map(|s| s.to_string()));
    }
    let mut out: Vec<String> = vec![];
    for d in all {
        let d = d.trim_end_matches('/').to_string();
        let d = if d.is_empty() { "/".to_string() } else { d };
        if usable(&d) && !out.contains(&d) {
            out.push(d);
        }
    }
    Some(out.join(":"))
}

static SESSION_LOGIN: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);

/// [`session_path`] for this process: the login shell asked at most once a
/// [`SHELL_CACHE`] (a chat start must not wait on a profile every time).
pub fn for_session(cfg: &crate::config::SessionsConfig) -> Option<String> {
    use crate::config::PathMode;
    let login = if cfg.path == PathMode::Login {
        let mut g = SESSION_LOGIN.lock().unwrap_or_else(|e| e.into_inner());
        match &*g {
            Some((at, p)) if at.elapsed() < SHELL_CACHE => p.clone(),
            _ => {
                let p = login_shell().and_then(|s| login_path(&s, SHELL_TIMEOUT));
                *g = Some((Instant::now(), p.clone()));
                p
            }
        }
    } else {
        None
    };
    session_path(
        cfg,
        std::env::var("PATH").ok().as_deref(),
        login.as_deref(),
        &tmuxedo_holder::home_dir(),
    )
}

/// The user's login shell: `$SHELL` when it is an absolute path.
pub fn login_shell() -> Option<PathBuf> {
    if cfg!(windows) {
        return None;
    }
    std::env::var_os("SHELL").map(PathBuf::from).filter(|p| p.is_absolute())
}

/// `<shell> -lc <script>`'s standard output, or None when it fails or takes
/// longer than `timeout` (a profile waiting on input, a slow network mount).
pub fn shell_output(shell: &Path, script: &str, timeout: Duration) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = spawn_retrying_busy(
        Command::new(shell)
            .args(["-lc", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let r = rx.recv_timeout(timeout);
    if r.is_err() {
        let _ = child.kill();
    }
    let ok = child.wait().is_ok_and(|st| st.success());
    r.ok().filter(|_| ok)
}

/// Spawn, retrying while exec says ETXTBSY ("text file busy"). A file that
/// was just written can still be open for writing in a child that another
/// thread forked and has not exec'd yet (O_CLOEXEC only closes it at exec),
/// and Linux then refuses to exec it. The window lasts microseconds, so a few
/// short retries clear it; any other error returns at once.
fn spawn_retrying_busy(cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    let mut tries = 0;
    loop {
        match cmd.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            r => return r,
        }
    }
}

/// The last non-empty line: a profile may print a banner first.
fn last_line(s: &str) -> Option<&str> {
    s.lines().map(str::trim).rfind(|l| !l.is_empty())
}

/// The login shell's PATH.
pub fn login_path(shell: &Path, timeout: Duration) -> Option<String> {
    let s = shell_output(shell, r#"printf '%s\n' "$PATH""#, timeout)?;
    last_line(&s).map(str::to_owned)
}

/// A program name a shell script can carry unquoted.
fn plain_name(bin: &str) -> bool {
    !bin.is_empty() && !bin.starts_with('-') && bin.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c))
}

/// `<shell> -lc 'command -v <bin>'`: an executable file (not an alias or a
/// function), and not one of the shims.
pub fn login_lookup(shell: &Path, bin: &str, shim: Option<&Path>, timeout: Duration) -> Option<PathBuf> {
    if !plain_name(bin) {
        return None;
    }
    let s = shell_output(shell, &format!("command -v {bin}"), timeout)?;
    let p = PathBuf::from(last_line(&s)?);
    (p.is_absolute() && crate::platform::executable_file(&p) && !in_dir(&p, shim)).then_some(p)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || a.canonicalize()
            .ok()
            .is_some_and(|x| b.canonicalize().ok().as_deref() == Some(x.as_path()))
}

fn in_dir(p: &Path, dir: Option<&Path>) -> bool {
    match (p.parent(), dir) {
        (Some(parent), Some(d)) => same_dir(parent, d),
        _ => false,
    }
}

/// The first `bin` in `dirs`, skipping the `shim` folder.
pub fn search<I: IntoIterator<Item = PathBuf>>(bin: &str, dirs: I, shim: Option<&Path>) -> Option<PathBuf> {
    let names = crate::platform::program_file_names(bin);
    for dir in dirs.into_iter().filter(|d| !d.as_os_str().is_empty()) {
        if shim.is_some_and(|s| same_dir(&dir, s)) {
            continue;
        }
        if let Some(p) = names
            .iter()
            .map(|n| dir.join(n))
            .find(|p| crate::platform::executable_file(p))
        {
            return Some(p);
        }
    }
    None
}

/// Where [`find`] looked, for the refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotFound {
    pub bin: String,
    /// The runner's own PATH.
    pub path: String,
    /// The login shell asked, if there was one.
    pub shell: Option<PathBuf>,
    /// The known install folders.
    pub dirs: Vec<PathBuf>,
}

impl NotFound {
    /// "<name> is not installed on this machine …": where it looked, and
    /// what to do when it is installed after all.
    pub fn message(&self, name: &str) -> String {
        let bin = &self.bin;
        let path = if self.path.is_empty() { "(empty)" } else { &self.path };
        let shell = match &self.shell {
            Some(s) => format!("your login shell (`{} -lc 'command -v {bin}'`)", s.display()),
            None => "no login shell ($SHELL is not set)".to_string(),
        };
        let dirs: Vec<String> = self.dirs.iter().map(|d| d.display().to_string()).collect();
        let dirs = if dirs.is_empty() {
            "(none)".to_string()
        } else {
            dirs.join(", ")
        };
        format!(
            "{name} is not installed on this machine, or the runner cannot see it. Looked for `{bin}` on the \
             runner's PATH ({path}), in {shell}, and in {dirs}. If it is installed: run `{exe} install-service` \
             again from a terminal where `{bin}` works (it gives the service that terminal's PATH), or link it \
             into ~/.local/bin, then restart the runner.",
            exe = crate::migrate::BIN,
        )
    }
}

/// Inputs to [`find_with`], so it can be tested without the real
/// environment.
pub struct Where {
    pub path: OsString,
    pub shell: Option<PathBuf>,
    pub home: PathBuf,
    pub timeout: Duration,
}

/// The real `bin`: on `w.path`, then by the login shell, then in the known
/// install folders. Never the shim.
pub fn find_with(bin: &str, shim: Option<&Path>, w: &Where) -> Result<PathBuf, NotFound> {
    if let Some(p) = search(bin, std::env::split_paths(&w.path), shim) {
        return Ok(p);
    }
    if let Some(p) = w
        .shell
        .as_deref()
        .and_then(|sh| cached_login_lookup(sh, bin, shim, w.timeout))
    {
        return Ok(p);
    }
    let dirs = known_dirs(&w.home);
    if let Some(p) = search(bin, dirs.clone(), shim) {
        return Ok(p);
    }
    Err(NotFound {
        bin: bin.to_string(),
        path: w.path.to_string_lossy().into_owned(),
        shell: w.shell.clone(),
        dirs,
    })
}

/// [`find_with`] with this process's PATH, `$SHELL` and home folder.
pub fn find(bin: &str, shim: Option<&Path>) -> Result<PathBuf, NotFound> {
    let w = Where {
        path: std::env::var_os("PATH").unwrap_or_default(),
        shell: login_shell(),
        home: tmuxedo_holder::home_dir(),
        timeout: SHELL_TIMEOUT,
    };
    find_with(bin, shim, &w)
}

type Key = (PathBuf, String, Option<PathBuf>);
type Cache = HashMap<Key, (Instant, Option<PathBuf>)>;
static LOGIN_CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// [`login_lookup`], each answer (found or not) reused for a minute; a hit
/// is checked again before it is used.
fn cached_login_lookup(shell: &Path, bin: &str, shim: Option<&Path>, timeout: Duration) -> Option<PathBuf> {
    let key = (shell.to_path_buf(), bin.to_string(), shim.map(Path::to_path_buf));
    let now = Instant::now();
    if let Some((at, hit)) = LOGIN_CACHE
        .lock()
        .ok()
        .and_then(|c| c.as_ref().and_then(|m| m.get(&key).cloned()))
    {
        if now.duration_since(at) < SHELL_CACHE && hit.as_deref().is_none_or(crate::platform::executable_file) {
            return hit;
        }
    }
    let hit = login_lookup(shell, bin, shim, timeout);
    if let Ok(mut c) = LOGIN_CACHE.lock() {
        c.get_or_insert_with(HashMap::new).insert(key, (now, hit.clone()));
    }
    hit
}

/// The PATH install-service writes into the services: see [`service_path`].
pub fn for_service() -> String {
    let home = tmuxedo_holder::home_dir();
    let login = login_shell().and_then(|s| login_path(&s, SHELL_TIMEOUT));
    let current = std::env::var("PATH").ok();
    let shim = crate::paths::state_dir().join("shim");
    service_path(login.as_deref(), current.as_deref(), &home, &[shim.as_path()])
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::{PathMode, SessionsConfig};
    use std::os::unix::fs::PermissionsExt;

    // live 2026-12-21: 15 cortex workers on a Mac whose runner runs under launchd wrote "no gh on this machine";
    // gh was in /opt/homebrew/bin, which the login shell has and the bare service PATH does not
    #[test]
    fn a_login_session_path_adds_the_login_shell_and_install_folders_and_keeps_the_runners() {
        let home = Path::new("/Users/u");
        let p = session_path(
            &SessionsConfig::default(),
            Some("/Users/u/.tmuxedo/shim:/usr/bin:/bin"),
            Some("/opt/homebrew/bin:/usr/bin"),
            home,
        )
        .unwrap();
        let d: Vec<&str> = p.split(':').collect();
        assert_eq!(
            &d[..3],
            &["/Users/u/.tmuxedo/shim", "/usr/bin", "/bin"],
            "the runner's own PATH first, shims kept"
        );
        assert!(d.contains(&"/opt/homebrew/bin"), "{p}");
        assert!(d.contains(&"/Users/u/.local/bin"), "{p}");
        assert_eq!(d.iter().filter(|x| **x == "/usr/bin").count(), 1, "no duplicates: {p}");
    }

    #[test]
    fn inherit_leaves_the_path_alone_and_prepend_goes_first() {
        let home = Path::new("/home/u");
        let inherit = SessionsConfig {
            path: PathMode::Inherit,
            path_prepend: vec![],
        };
        assert_eq!(session_path(&inherit, Some("/usr/bin"), Some("/opt/x"), home), None);
        let pre = SessionsConfig {
            path: PathMode::Inherit,
            path_prepend: vec!["/opt/tools/bin".into(), "rel/bin".into()],
        };
        assert_eq!(
            session_path(&pre, Some("/usr/bin:/bin"), Some("/opt/x"), home).as_deref(),
            Some("/opt/tools/bin:/usr/bin:/bin"),
            "inherit with prepend: only the given folders added, a relative one dropped"
        );
    }

    fn exe(p: &Path, body: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn service_path_puts_login_path_and_install_dirs_first_proof_tmuxedo_followups_runner_path() {
        // proof:tmuxedo-followups/runner-path
        let home = Path::new("/home/u");
        let shim = Path::new("/home/u/.local/state/tmuxedo/shim");
        let p = service_path(
            Some("/home/u/.nvm/versions/node/v22/bin:/usr/bin:relative:/home/u/.local/state/tmuxedo/shim"),
            Some("/usr/bin:/bin:/opt/x/bin/"),
            home,
            &[shim],
        );
        let v: Vec<&str> = p.split(':').collect();
        assert_eq!(v[0], "/home/u/.nvm/versions/node/v22/bin");
        assert_eq!(v[1], "/usr/bin");
        for d in [
            "/home/u/.local/bin",
            "/home/u/.npm-global/bin",
            "/home/u/.bun/bin",
            "/opt/x/bin",
            "/sbin",
        ] {
            assert!(v.contains(&d), "{d} missing from {p}");
        }
        assert!(!v.contains(&"relative"), "{p}");
        assert!(
            !v.iter().any(|d| d.ends_with("/shim")),
            "shims never shadow the CLI: {p}"
        );
        assert_eq!(v.iter().filter(|d| **d == "/usr/bin").count(), 1, "{p}");
    }

    #[test]
    fn service_path_without_a_login_shell_still_has_the_install_dirs() {
        let p = service_path(None, None, Path::new("/home/u"), &[]);
        assert!(
            p.starts_with("/home/u/.local/bin:/home/u/.npm-global/bin:/home/u/.bun/bin:"),
            "{p}"
        );
        assert!(p.ends_with("/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"), "{p}");
        assert!(!service_path(Some("/a\"b:/ok"), None, Path::new("/h"), &[]).contains('"'));
    }

    #[test]
    fn finds_the_cli_on_path_then_by_login_shell_then_in_install_dirs_proof_tmuxedo_followups_runner_path() {
        // proof:tmuxedo-followups/runner-path
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let on_path = t.path().join("bin");
        let shim = t.path().join("shim");
        exe(&shim.join("agent-a"), "#!/bin/sh\n");
        std::fs::create_dir_all(&on_path).unwrap();
        // The service PATH: shims first, nothing else useful.
        let path = std::env::join_paths([&shim, &on_path]).unwrap();
        let w = |shell: Option<&Path>| Where {
            path: path.clone(),
            shell: shell.map(Path::to_path_buf),
            home: home.clone(),
            timeout: Duration::from_secs(5),
        };

        // 1. Not anywhere: the refusal says where it looked and how to fix it.
        let e = find_with("agent-a", Some(&shim), &w(None)).unwrap_err();
        let m = e.message("Agent A");
        assert!(m.starts_with("Agent A is not installed on this machine"), "{m}");
        assert!(m.contains(&on_path.display().to_string()), "names the runner PATH: {m}");
        assert!(m.contains(&home.join(".npm-global/bin").display().to_string()), "{m}");
        assert!(m.contains("install-service"), "{m}");

        // 2. Only the login shell knows it (e.g. nvm in ~/.bashrc).
        let real = t.path().join("nvm/bin/agent-a");
        exe(&real, "#!/bin/sh\n");
        let sh = t.path().join("login-sh");
        exe(
            &sh,
            &format!(
                "#!/bin/sh\n[ \"$1\" = -lc ] || exit 2\necho 'welcome banner'\n\
                 case \"$2\" in 'command -v agent-a') echo {};; *) exit 1;; esac\n",
                real.display()
            ),
        );
        assert_eq!(find_with("agent-a", Some(&shim), &w(Some(&sh))), Ok(real.clone()));
        let e = find_with("agent-b", Some(&shim), &w(Some(&sh))).unwrap_err();
        assert!(e
            .message("B")
            .contains(&format!("{} -lc 'command -v agent-b'", sh.display())));

        // 3. In a known install folder, with no shell.
        let bun = home.join(".bun/bin/agent-c");
        exe(&bun, "#!/bin/sh\n");
        assert_eq!(find_with("agent-c", Some(&shim), &w(None)), Ok(bun));

        // 4. On PATH wins over everything, and the shim is never the answer.
        let first = on_path.join("agent-a");
        exe(&first, "#!/bin/sh\n");
        assert_eq!(find_with("agent-a", Some(&shim), &w(Some(&sh))), Ok(first));
    }

    #[test]
    fn a_login_shell_that_hangs_or_answers_with_the_shim_is_ignored() {
        let t = tempfile::tempdir().unwrap();
        let shim = t.path().join("shim");
        exe(&shim.join("agent-a"), "#!/bin/sh\n");
        let sh = t.path().join("sh-shim");
        exe(&sh, &format!("#!/bin/sh\necho {}\n", shim.join("agent-a").display()));
        assert_eq!(login_lookup(&sh, "agent-a", Some(&shim), Duration::from_secs(5)), None);
        let slow = t.path().join("sh-slow");
        exe(&slow, "#!/bin/sh\nexec sleep 30\n");
        let at = Instant::now();
        assert_eq!(login_lookup(&slow, "agent-a", None, Duration::from_millis(300)), None);
        assert!(at.elapsed() < Duration::from_secs(10));
        assert_eq!(login_lookup(&sh, "a;rm -rf /", None, Duration::from_secs(1)), None);
    }

    #[test]
    fn login_path_takes_the_last_line() {
        let t = tempfile::tempdir().unwrap();
        let sh = t.path().join("sh");
        exe(&sh, "#!/bin/sh\necho hello\necho /a/bin:/usr/bin\n");
        assert_eq!(
            login_path(&sh, Duration::from_secs(5)).as_deref(),
            Some("/a/bin:/usr/bin")
        );
    }

    /// CI (PR #260, 2026-11-28) saw login_path_takes_the_last_line get None:
    /// the script it had just written was held open by another test thread's
    /// fork, and exec failed with ETXTBSY. Writing and running scripts from
    /// many threads at once must still answer every time.
    #[test]
    fn a_just_written_shell_runs_while_other_threads_fork_proof_main_fix_4829() {
        // proof:main-fix/4829
        let t = tempfile::tempdir().unwrap();
        let root = t.path().to_path_buf();
        let threads: Vec<_> = (0..16)
            .map(|i| {
                let root = root.clone();
                std::thread::spawn(move || {
                    for j in 0..20 {
                        let sh = root.join(format!("sh-{i}-{j}"));
                        exe(&sh, "#!/bin/sh\necho /x/bin\n");
                        assert_eq!(
                            login_path(&sh, Duration::from_secs(10)).as_deref(),
                            Some("/x/bin"),
                            "{i}/{j}"
                        );
                    }
                })
            })
            .collect();
        for h in threads {
            h.join().unwrap();
        }
    }
}
