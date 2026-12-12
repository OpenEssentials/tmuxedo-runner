//! `tmuxedo secret exec NAME… -- cmd` and the MCP `secret-exec` wrapper
//! (docs/design/secrets-and-env.md §4.1).
//!
//! The values never pass through the caller. The CLI hands the runner its
//! stdin, stdout and stderr (SCM_RIGHTS over a 0600 socket next to the runner
//! socket) with the request; the runner checks who asks, fetches the values,
//! and starts the program itself with them in its environment and the
//! caller's descriptors as its stdio. Output that reaches the pane's terminal
//! goes through the pane's masker like any other byte. The CLI waits, forwards
//! SIGINT/SIGTERM/SIGHUP/SIGQUIT, and exits with the program's status.
//!
//! Wire (one connection per run):
//!   → sendmsg: JSON line `{names | drops, file?, argv, cwd, path, env?, mcp?: {plugin, server}}` + 3 fds
//!   ← `{"started": pid}` or `{"error": {code, message}}`
//!   → `signal <n>` lines (optional)
//!   ← `{"exit": code}` or `{"signal": n}`
//!
//! On Windows (docs/design/windows.md §19.11) the socket is the `exec` pipe
//! beside the runner's (this user only), the caller's pid comes from the pipe
//! (`GetNamedPipeClientProcessId`), and instead of descriptors the request
//! names the caller's three standard handles, which the CLI made inheritable:
//!   → JSON line `{names, argv, cwd, path, env, mcp?, stdio: [in, out, err]}`
//!   ← `{"started": pid}` or `{"error": …}`, then `{"exit": code}`
//! The runner starts the program with the caller as its parent process
//! (`PROC_THREAD_ATTRIBUTE_PARENT_PROCESS`), so it inherits those handles, the
//! caller's console and token, and the pane's job object, while its
//! environment (with the values) comes from the runner. Ctrl+C reaches it
//! through the shared console; the CLI ignores Ctrl+C while it waits.
//!
//! `drops` instead of `names` (`tmuxedo secret exec --drop NAME`) uses keys
//! handed to this pane or chat for a few minutes (docs/design/secret-drop.md
//! §9.2, secrets/drop.rs) instead of the vault. The request is read strictly:
//! a key this runner does not know is refused by name (`unknown_field`), so a
//! newer CLI fails loudly here instead of losing what it asked for. A runner
//! from before drops answers a `drops` request "names and a command are
//! required", which the CLI words as "update the runner".
//!
//! Not a sandbox: a program that is allowed can still print or store the
//! value. The allowlist is for the resolved path of argv[0], so a shell is
//! refused unless allowed by name.

use std::path::{Path, PathBuf};

/// A request the runner thread hands the daemon; `reply` gets the values
/// (name, value) or a refusal (code, message).
/// The values, or (code, message).
pub type ExecAnswer = Result<Vec<(String, zeroize::Zeroizing<Vec<u8>>)>, (String, String)>;

pub struct ExecAsk {
    pub pid: i32,
    /// Vault secret names; empty when `drops` is not.
    pub names: Vec<String>,
    /// Dropped keys (secrets/drop.rs); empty for a vault request.
    pub drops: Vec<String>,
    /// `--file`: the drops go to the program on pipes (`/dev/fd/N`), not in
    /// its environment; only drops given with the file mode allow it.
    pub file: bool,
    pub program: String,
    pub mcp: Option<(String, String)>,
    pub reply: std::sync::mpsc::Sender<ExecAnswer>,
}

/// The keys an exec request may carry (`stdio`: Windows only). Any other is
/// `unknown_field`, named.
pub const REQUEST_FIELDS: &[&str] = &["names", "drops", "file", "argv", "cwd", "path", "env", "mcp", "stdio"];

/// What a request asks for: vault names or drop names, and the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub names: Vec<String>,
    pub drops: Vec<String>,
    /// `file: true` (`secret exec --drop NAME --file`, §9.3).
    pub file: bool,
    pub argv: Vec<String>,
}

/// Read the parts of a request both transports share, strictly, or the
/// (code, message) to refuse it with.
pub fn parse_asked(req: &serde_json::Value) -> Result<Asked, (String, String)> {
    let bad = |m: &str| ("invalid_request".to_string(), m.to_string());
    let Some(obj) = req.as_object() else {
        return Err(bad("not JSON"));
    };
    if let Some(k) = obj.keys().find(|k| !REQUEST_FIELDS.contains(&k.as_str())) {
        let k: String = k.chars().take(64).collect();
        return Err(("unknown_field".to_string(), format!("unknown field: {k}")));
    }
    let strings = |k: &str| -> Vec<String> {
        req[k]
            .as_array()
            .map(|a| a.iter().filter_map(|n| n.as_str().map(String::from)).collect())
            .unwrap_or_default()
    };
    let (names, drops, argv) = (strings("names"), strings("drops"), strings("argv"));
    if !names.is_empty() && !drops.is_empty() {
        return Err(bad(
            "dropped keys (--drop) and vault secrets do not mix in one call; run them separately",
        ));
    }
    if !drops.is_empty() && !req["mcp"].is_null() {
        return Err(bad("a dropped key is not for an MCP server"));
    }
    let asked = if drops.is_empty() { &names } else { &drops };
    if asked.is_empty() || argv.is_empty() || asked.len() > 32 {
        return Err(bad("names and a command are required"));
    }
    if let Some(d) = drops.iter().find(|d| !tmuxedo_protocol::drop::valid_name(d)) {
        let d: String = d.chars().take(64).collect();
        return Err(bad(&format!("{d} is not a key name ([A-Z_][A-Z0-9_]*)")));
    }
    let file = match req.get("file") {
        None | Some(serde_json::Value::Bool(false)) => false,
        Some(serde_json::Value::Bool(true)) => true,
        Some(_) => return Err(bad("file must be true or false")),
    };
    if file && drops.is_empty() {
        return Err(bad("file is for dropped keys (--drop) only"));
    }
    Ok(Asked {
        names,
        drops,
        file,
        argv,
    })
}

/// `/dev/fd/N`, the path a `--file` drop reaches the program at.
pub fn fd_path(fd: i32) -> String {
    format!("/dev/fd/{fd}")
}

/// `--file`: every `@drop:NAME` in the arguments (a whole word or inside one,
/// `--token-file=@drop:NAME`) becomes the path the key is read from. A name
/// is matched whole: `@drop:KEY` does not touch `@drop:KEY_2`. Only paths are
/// put in, never a value. argv[0] (the program) is left as it is.
pub fn rewrite_drop_args(argv: &[String], paths: &[(String, String)]) -> Vec<String> {
    let word = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
    let one = |a: &str| -> String {
        let mut out = String::with_capacity(a.len());
        let mut rest = a;
        while let Some(i) = rest.find("@drop:") {
            out.push_str(&rest[..i]);
            let after = &rest[i + "@drop:".len()..];
            let end = after.find(|c: char| !word(c)).unwrap_or(after.len());
            match paths.iter().find(|(n, _)| n == &after[..end]) {
                Some((_, p)) => out.push_str(p),
                None => out.push_str(&rest[i..i + "@drop:".len() + end]),
            }
            rest = &after[end..];
        }
        out.push_str(rest);
        out
    };
    argv.iter()
        .enumerate()
        .map(|(i, a)| if i == 0 { a.clone() } else { one(a) })
        .collect()
}

/// What a runner from before drops answers a `drops` request (it reads only
/// `names`); the CLI turns it into "update the runner".
pub const OLD_RUNNER_ANSWER: &str = "invalid_request: names and a command are required";

pub fn socket_path(runner_socket: &Path) -> PathBuf {
    crate::platform::sibling_endpoint(runner_socket, "secret-exec.sock", crate::platform::pipe::Endpoint::Exec)
}

/// Resolve argv[0] the way exec would, with the caller's PATH, to a
/// canonical absolute path (symlinks followed).
#[cfg(unix)]
pub fn resolve_program(argv0: &str, path: &str, cwd: &Path) -> Option<PathBuf> {
    let found = if argv0.contains('/') {
        let p = Path::new(argv0);
        Some(if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) })
    } else {
        path.split(':')
            .filter(|d| !d.is_empty())
            .map(|d| Path::new(d).join(argv0))
            .find(|p| is_executable(p))
    }?;
    let real = std::fs::canonicalize(&found).ok()?;
    is_executable(&real).then_some(real)
}

/// Windows: found the way a pane's program is (the caller's `PATH`, then
/// `.com`, `.exe`, `.bat`, `.cmd`; a name with a folder is relative to the
/// caller's folder), never by `CreateProcessW`'s own search, which looks in
/// the runner's folders first. Then the final path, written plainly.
#[cfg(windows)]
pub fn resolve_program(argv0: &str, path: &str, cwd: &Path) -> Option<PathBuf> {
    let cwd = cwd.to_str()?;
    let found =
        tmuxedo_holder::platform::spawn::resolve_program(argv0, Some(path), Some(cwd), |p| Path::new(p).is_file())
            .ok()?;
    let real = canonical(Path::new(&found))?;
    is_executable(&real).then_some(real)
}

/// `std::fs::canonicalize`, with Windows' `\\?\` prefix taken off again
/// ([`plain_path`]), so a program reads `C:\…` in policies and prompts.
fn canonical(p: &Path) -> Option<PathBuf> {
    let c = std::fs::canonicalize(p).ok()?;
    match c.to_str() {
        Some(s) if cfg!(windows) => Some(PathBuf::from(plain_path(s))),
        _ => Some(c),
    }
}

/// A Windows final path without the verbatim prefix: `\\?\C:\x` is
/// `C:\x`, `\\?\UNC\srv\share\x` is `\\srv\share\x`; anything else is
/// returned as it is.
pub fn plain_path(s: &str) -> String {
    if let Some(r) = s.strip_prefix(r"\\?\") {
        if r.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(r"UNC\")) {
            return format!(r"\\{}", &r[4..]);
        }
        let b = r.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return r.to_string();
        }
    }
    s.to_string()
}

fn is_executable(p: &Path) -> bool {
    crate::platform::executable_file(p)
}

/// Does `program` (a resolved absolute path) match an allowlist entry: a bare
/// name matches the file name (`gh`), an absolute path matches exactly.
pub fn program_allowed(program: &Path, allowed: &[String]) -> bool {
    let name = program.file_name().and_then(|n| n.to_str()).unwrap_or("");
    allowed.iter().any(|a| {
        let a = a.split_whitespace().next().unwrap_or("");
        if Path::new(a).is_absolute() || a.starts_with('/') {
            canonical(Path::new(a)).is_some_and(|c| same_path(&c, program))
        } else {
            name_matches(a, name, cfg!(windows))
        }
    })
}

fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// Does the allowlist word `entry` (a bare name) name the program file
/// `file_name`? Unix: the exact file name. Windows: without case, and the
/// program extension may be left out, as one types it (`gh` names `gh.exe`,
/// `npm` names `npm.cmd`); `gh.exe` still names only `gh.exe`.
pub fn name_matches(entry: &str, file_name: &str, windows: bool) -> bool {
    if entry.is_empty() {
        return false;
    }
    if !windows {
        return entry == file_name;
    }
    let (e, f) = (entry.to_lowercase(), file_name.to_lowercase());
    if e == f {
        return true;
    }
    [".com", ".exe", ".bat", ".cmd"]
        .iter()
        .any(|x| f.strip_suffix(x).is_some_and(|stem| stem == e))
}

/// A Windows request, read and checked (pure, so it is tested on every OS).
#[derive(Debug, Clone, PartialEq)]
pub struct WinRequest {
    pub names: Vec<String>,
    pub drops: Vec<String>,
    pub argv: Vec<String>,
    pub cwd: String,
    pub path: String,
    /// The caller's environment; None: the runner's own.
    pub env: Option<Vec<(String, String)>>,
    pub mcp: Option<(String, String)>,
    /// The caller's stdin, stdout and stderr handle values (0: none).
    pub stdio: [u64; 3],
}

/// Read a Windows request line, or the (code, message) to refuse it with.
pub fn parse_win_request(line: &[u8]) -> Result<WinRequest, (String, String)> {
    let bad = |m: &str| ("invalid_request".to_string(), m.to_string());
    let req: serde_json::Value = serde_json::from_slice(line).map_err(|_| bad("not JSON"))?;
    let Asked {
        names,
        drops,
        file,
        argv,
    } = parse_asked(&req)?;
    if file {
        // The pipe and FIFO forms are Unix only (§9.3); Windows keeps exec.
        return Err((
            "feature_missing".to_string(),
            "--file is not supported on Windows; use the key from the environment".to_string(),
        ));
    }
    let cwd = req["cwd"]
        .as_str()
        .filter(|c| !c.is_empty())
        .ok_or_else(|| bad("cwd is required"))?;
    let stdio = req["stdio"]
        .as_array()
        .filter(|a| a.len() == 3)
        .and_then(|a| {
            let v: Vec<u64> = a
                .iter()
                .filter_map(|h| h.as_u64())
                .filter(|&h| h <= u32::MAX as u64)
                .collect();
            <[u64; 3]>::try_from(v).ok()
        })
        .ok_or_else(|| bad("stdio not passed"))?;
    let env = req["env"].as_object().map(|m| {
        m.iter()
            .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
            .collect()
    });
    let mcp = match (req["mcp"]["plugin"].as_str(), req["mcp"]["server"].as_str()) {
        (Some(p), Some(sv)) => Some((p.to_string(), sv.to_string())),
        _ => None,
    };
    Ok(WinRequest {
        names,
        drops,
        argv,
        cwd: cwd.to_string(),
        path: req["path"].as_str().unwrap_or("").to_string(),
        env,
        mcp,
        stdio,
    })
}

/// The child's environment on Windows: the caller's (or the runner's), then
/// the values, which replace a variable of the same name whatever its case.
/// A value that is not text cannot be put in a Windows environment.
pub fn win_env(
    base: Vec<(String, String)>,
    values: &[(String, zeroize::Zeroizing<Vec<u8>>)],
) -> Result<Vec<(String, String)>, (String, String)> {
    let mut env: Vec<(String, String)> = base
        .into_iter()
        .filter(|(k, _)| !values.iter().any(|(n, _)| n.eq_ignore_ascii_case(k)))
        .collect();
    for (k, v) in values {
        let v = std::str::from_utf8(v).map_err(|_| {
            (
                "invalid_value".to_string(),
                format!("{k} is not text and cannot be put in a Windows environment"),
            )
        })?;
        env.push((k.clone(), v.to_string()));
    }
    Ok(env)
}

// The transport. Unix: descriptors over a unix socket (SCM_RIGHTS).
// Windows: the caller's handle values over the exec pipe, the caller as the
// program's parent process.
#[cfg(unix)]
#[path = "exec_unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "exec_windows.rs"]
mod transport;
pub use transport::{client, serve};

// Unix: descriptor passing (SCM_RIGHTS).
#[cfg(all(test, unix))]
mod tests {
    use super::transport::{recv_with_fds, send_with_fds};
    use super::*;
    use serde_json::{json, Value};
    use std::os::unix::net::UnixStream;

    #[test]
    fn programs_resolve_and_match_by_name_or_path() {
        let sh = resolve_program("sh", "/nonexistent:/bin:/usr/bin", Path::new("/")).unwrap();
        assert!(sh.is_absolute());
        assert!(resolve_program("no-such-program-xyz", "/bin:/usr/bin", Path::new("/")).is_none());
        let name = sh.file_name().unwrap().to_str().unwrap().to_string();
        assert!(program_allowed(&sh, &[name]));
        assert!(program_allowed(&sh, &[sh.display().to_string()]));
        assert!(!program_allowed(&sh, &["gh".into(), "/usr/bin/git".into()]));
        assert!(!program_allowed(&sh, &[]));
    }

    /// A request larger than a small socket buffer (macOS: 8 KiB) arrives in
    /// parts; the runner reads it whole, descriptors and all.
    #[test]
    fn a_large_request_arrives_whole_with_its_descriptors() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut line = json!({"env": {"BIG": "x".repeat(40 * 1024)}}).to_string().into_bytes();
        line.push(b'\n');
        let want = line.len() - 1;
        let sender = std::thread::spawn(move || send_with_fds(&a, &line, &[0, 1, 2]).unwrap());
        let (got, fds) = recv_with_fds(&b).unwrap();
        sender.join().unwrap();
        assert_eq!(fds.len(), 3);
        assert_eq!(got.len(), want);
        let v: Value = serde_json::from_slice(&got).unwrap();
        assert_eq!(v["env"]["BIG"].as_str().unwrap().len(), 40 * 1024);
    }
}

// The pure parts of the Windows form, on every OS.
#[cfg(test)]
mod pure_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn windows_names_match_without_case_or_extension() {
        assert!(name_matches("gh", "gh.exe", true));
        assert!(name_matches("GH", "gh.EXE", true));
        assert!(name_matches("npm", "npm.cmd", true));
        assert!(name_matches("gh.exe", "gh.exe", true));
        assert!(!name_matches("gh.exe", "gh.com", true));
        assert!(!name_matches("gh", "gh.ps1", true));
        assert!(!name_matches("gh", "ghx.exe", true));
        assert!(!name_matches("", "gh.exe", true));
        assert!(!name_matches("", "", true));
        // Unix: exactly the file name.
        assert!(name_matches("gh", "gh", false));
        assert!(!name_matches("GH", "gh", false));
        assert!(!name_matches("gh", "gh.exe", false));
    }

    #[test]
    fn verbatim_prefixes_come_off() {
        assert_eq!(plain_path(r"\\?\C:\Tools\gh.exe"), r"C:\Tools\gh.exe");
        assert_eq!(plain_path(r"\\?\UNC\srv\share\gh.exe"), r"\\srv\share\gh.exe");
        assert_eq!(plain_path(r"\\?\unc\srv\x"), r"\\srv\x");
        // A volume GUID path stays as it is (there is no plain form).
        let guid = r"\\?\Volume{0b1c}\x.exe";
        assert_eq!(plain_path(guid), guid);
        assert_eq!(plain_path(r"C:\x"), r"C:\x");
        assert_eq!(plain_path("/usr/bin/gh"), "/usr/bin/gh");
        assert_eq!(plain_path(r"\\?\é"), r"\\?\é");
    }

    #[test]
    fn a_windows_request_is_read_and_checked() {
        let line = json!({
            "names": ["GH_TOKEN"], "argv": ["gh", "auth", "status"], "cwd": r"C:\proj",
            "path": r"C:\Windows\System32;C:\Tools", "env": {"PATH": r"C:\Tools", "N": 1},
            "stdio": [12, 16, 0], "mcp": {"plugin": "claude", "server": "linear"},
        })
        .to_string();
        let r = parse_win_request(line.as_bytes()).unwrap();
        assert_eq!(r.names, ["GH_TOKEN"]);
        assert_eq!(r.argv, ["gh", "auth", "status"]);
        assert_eq!(r.cwd, r"C:\proj");
        assert_eq!(r.stdio, [12, 16, 0]);
        // Only string values reach the environment.
        assert_eq!(r.env, Some(vec![("PATH".into(), r"C:\Tools".into())]));
        assert_eq!(r.mcp, Some(("claude".into(), "linear".into())));

        let refused = |v: serde_json::Value| parse_win_request(v.to_string().as_bytes()).unwrap_err().1;
        let base = || json!({"names": ["A"], "argv": ["x"], "cwd": r"C:\", "stdio": [1, 2, 3]});
        assert_eq!(parse_win_request(b"{nope").unwrap_err().1, "not JSON");
        let mut v = base();
        v["names"] = json!([]);
        assert_eq!(refused(v), "names and a command are required");
        let mut v = base();
        v["names"] = json!((0..33).map(|i| format!("N{i}")).collect::<Vec<_>>());
        assert_eq!(refused(v), "names and a command are required");
        let mut v = base();
        v["argv"] = json!([]);
        assert_eq!(refused(v), "names and a command are required");
        let mut v = base();
        v["cwd"] = json!("");
        assert_eq!(refused(v), "cwd is required");
        for stdio in [
            json!([1, 2]),
            json!([1, 2, "3"]),
            json!([1, 2, -3]),
            json!([1, 2, 1u64 << 33]),
            json!(null),
        ] {
            let mut v = base();
            v["stdio"] = stdio;
            assert_eq!(refused(v), "stdio not passed");
        }
        let r = parse_win_request(base().to_string().as_bytes()).unwrap();
        assert_eq!((r.env, r.mcp, r.path.as_str()), (None, None, ""));
    }

    // proof:secret-drop/use
    #[test]
    fn requests_are_read_strictly_and_drops_do_not_mix_with_names() {
        let ok = parse_asked(&json!({"drops": ["API_KEY"], "argv": ["gh"], "cwd": "/", "env": {}})).unwrap();
        assert_eq!(
            (ok.drops, ok.names, ok.argv),
            (vec!["API_KEY".to_string()], vec![], vec!["gh".to_string()])
        );
        let e = parse_asked(&json!({"drops": ["A"], "argv": ["gh"], "asVar": "X"})).unwrap_err();
        assert_eq!(e, ("unknown_field".to_string(), "unknown field: asVar".to_string()));
        let e = parse_asked(&json!({"drops": ["A"], "names": ["B"], "argv": ["gh"]})).unwrap_err();
        assert!(e.1.contains("do not mix"), "{e:?}");
        let e =
            parse_asked(&json!({"drops": ["A"], "argv": ["gh"], "mcp": {"plugin": "p", "server": "s"}})).unwrap_err();
        assert!(e.1.contains("MCP"), "{e:?}");
        let e = parse_asked(&json!({"drops": ["a b"], "argv": ["gh"]})).unwrap_err();
        assert!(e.1.contains("not a key name"), "{e:?}");
        // What an old runner says to `drops` is what this one says with neither.
        let e = parse_asked(&json!({"argv": ["gh"]})).unwrap_err();
        assert_eq!(format!("{}: {}", e.0, e.1), OLD_RUNNER_ANSWER);
        // Vault requests are as before.
        assert!(
            parse_asked(&json!({"names": ["GH_TOKEN"], "argv": ["gh"], "mcp": {"plugin": "p", "server": "s"}})).is_ok()
        );
    }

    // proof:secret-drop/use
    #[test]
    fn file_requests_and_drop_words_in_arguments() {
        let ok = parse_asked(&json!({"drops": ["SA_JSON"], "file": true, "argv": ["gcloud"]})).unwrap();
        assert!(ok.file);
        assert!(
            !parse_asked(&json!({"drops": ["A"], "file": false, "argv": ["x"]}))
                .unwrap()
                .file
        );
        let e = parse_asked(&json!({"drops": ["A"], "file": "yes", "argv": ["x"]})).unwrap_err();
        assert!(e.1.contains("true or false"), "{e:?}");
        let e = parse_asked(&json!({"names": ["A"], "file": true, "argv": ["x"]})).unwrap_err();
        assert!(e.1.contains("dropped keys"), "{e:?}");
        // Windows keeps exec.
        let w = json!({"drops": ["A"], "file": true, "argv": ["x"], "cwd": r"C:\\", "stdio": [1, 2, 3]});
        assert_eq!(
            parse_win_request(w.to_string().as_bytes()).unwrap_err().0,
            "feature_missing"
        );

        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let paths = vec![("KEY".to_string(), fd_path(5)), ("KEY_2".to_string(), fd_path(6))];
        assert_eq!(fd_path(5), "/dev/fd/5");
        assert_eq!(
            rewrite_drop_args(
                &s(&[
                    "@drop:KEY",
                    "--token-file",
                    "@drop:KEY",
                    "--b=@drop:KEY_2",
                    "x@drop:KEY,@drop:KEY_2y",
                    "@drop:OTHER",
                    "@drop:",
                    "@drop:KEYS"
                ]),
                &paths
            ),
            s(&[
                "@drop:KEY",
                "--token-file",
                "/dev/fd/5",
                "--b=/dev/fd/6",
                "x/dev/fd/5,/dev/fd/6y",
                "@drop:OTHER",
                "@drop:",
                "@drop:KEYS"
            ])
        );
    }

    #[test]
    fn values_replace_variables_of_any_case_and_must_be_text() {
        let z = |s: &[u8]| zeroize::Zeroizing::new(s.to_vec());
        let base = vec![
            ("Path".to_string(), "C:\\x".to_string()),
            ("gh_token".to_string(), "old".to_string()),
        ];
        let env = win_env(base.clone(), &[("GH_TOKEN".into(), z(b"new"))]).unwrap();
        assert_eq!(
            env,
            [
                ("Path".to_string(), "C:\\x".to_string()),
                ("GH_TOKEN".to_string(), "new".to_string())
            ]
        );
        let e = win_env(base, &[("BIN".into(), z(&[0xff, 0xfe]))]).unwrap_err();
        assert_eq!(e.0, "invalid_value");
        assert!(e.1.starts_with("BIN is not text"), "{}", e.1);
    }
}
