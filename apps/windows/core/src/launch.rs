//! How the app starts the runner (windows.md §11.2, §19.9; the Mac's
//! `LaunchSpec.runner`): `run --managed --no-start-holder` (the holder is its
//! own logon task, §5), the server and token in the environment, and the
//! signer as an inherited pipe handle named by `TMUXEDO_SIGNER_HANDLE`. The
//! handle is the only one the runner inherits besides its output pipe
//! (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, `win::spawn`).
//!
//! The command line and the environment block are built here, by the C
//! runtime's and Windows' rules, and unit-tested on any OS.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// The longest command line `CreateProcessW` accepts, in UTF-16 units.
pub const MAX_COMMAND_LINE: usize = 32_766;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// The child's whole environment (names as given; merged without case when built).
    pub env: Vec<(String, String)>,
}

/// What the runner is asked to do: the machine-side controls (windows.md §8.3,
/// mac-isolation.md §3), enforced by the runner whatever the server says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunnerOptions {
    pub work_dir: Option<String>,
    pub observe_only: bool,
    /// Serve only this account (learned from the first connection after pairing).
    pub allow_user: Option<String>,
    /// Confirm on this PC before remote control: the question's timeout in seconds.
    pub confirm_timeout: Option<u64>,
    /// The holder is this user's `\tmuxedo\holder` task (full access): the
    /// runner restarts an older holder build through it once the machine is
    /// idle (`TMUXEDO_HOLDER_RESTART=task`, holdertask).
    pub holder_task: bool,
}

/// An account id as the server issues them (letters, digits, `-`, `_`).
pub fn valid_user_id(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Variables the app passes through from its own environment; nothing else
/// of the app's (no stray secrets) reaches the runner.
pub const PASS_THROUGH: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "PATHEXT",
    "Path",
    "TEMP",
    "TMP",
    "USERNAME",
    "USERDOMAIN",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "COMPUTERNAME",
    "LANG",
];

/// The spec for the managed runner. `signer_handle`: the inheritable pipe
/// handle's value; `None` runs it without a signer (a token not bound to a key).
pub fn runner_spec(
    binary: PathBuf,
    server: &str,
    token: &str,
    signer_handle: Option<usize>,
    opts: &RunnerOptions,
    parent_env: &[(String, String)],
) -> LaunchSpec {
    let mut args = vec!["run".to_string(), "--managed".into(), "--no-start-holder".into()];
    if let Some(d) = &opts.work_dir {
        args.extend(["--work-dir".into(), d.clone()]);
    }
    if opts.observe_only {
        args.push("--observe-only".into());
    }
    if let Some(u) = opts.allow_user.as_deref().filter(|u| valid_user_id(u)) {
        args.extend(["--allow-user".into(), u.into()]);
    }
    if let Some(t) = opts.confirm_timeout {
        // The runner's flag keeps the Mac's name; it means "this machine".
        args.extend([
            "--confirm-on-mac".into(),
            "--confirm-timeout".into(),
            t.clamp(5, 300).to_string(),
        ]);
    }
    let mut env: Vec<(String, String)> = parent_env
        .iter()
        .filter(|(k, _)| PASS_THROUGH.iter().any(|p| p.eq_ignore_ascii_case(k)))
        .cloned()
        .collect();
    env.push(("TMUXEDO_SERVER".into(), server.into()));
    env.push(("TMUXEDO_RUNNER_TOKEN".into(), token.into()));
    env.push(("TMUXEDO_LAUNCHED_BY".into(), "tmuxedo-windows".into()));
    // Window share (live-view.md §4), as the Mac app does: the runner lists
    // this desktop's windows; nobody watches without the owner's open.
    env.push(("TMUXEDO_LIVE_WINDOWS".into(), "1".into()));
    if opts.holder_task {
        env.push(("TMUXEDO_HOLDER_RESTART".into(), "task".into()));
    }
    if let Some(h) = signer_handle {
        env.push(("TMUXEDO_SIGNER_HANDLE".into(), h.to_string()));
    }
    LaunchSpec {
        program: binary,
        args,
        env,
    }
}

/// Quote one argument (not the program name) so the C runtime's parser and
/// `CommandLineToArgvW` read it back unchanged.
pub fn quote_arg(arg: &str, out: &mut String) {
    let needs = arg.is_empty() || arg.chars().any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '"'));
    if !needs {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut slashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                out.push('"');
                slashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', slashes));
                out.push(c);
                slashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
}

/// The command line: the program name is quoted whole (it may not hold a
/// quote), each argument by [`quote_arg`]. NUL anywhere is refused.
pub fn command_line(program: &str, args: &[String]) -> Result<String, String> {
    if program.is_empty() || program.contains('"') || program.contains('\0') || args.iter().any(|a| a.contains('\0')) {
        return Err(format!("{program:?} cannot be started on Windows"));
    }
    let mut line = format!("\"{program}\"");
    for a in args {
        line.push(' ');
        quote_arg(a, &mut line);
    }
    if line.encode_utf16().count() > MAX_COMMAND_LINE {
        return Err("command line longer than Windows allows".into());
    }
    Ok(line)
}

/// A `CREATE_UNICODE_ENVIRONMENT` block: names merged without case (a later
/// one wins), sorted without case, `NAME=value\0…\0\0`.
pub fn env_block(vars: &[(String, String)]) -> Result<Vec<u16>, String> {
    let mut merged: BTreeMap<String, (&str, &str)> = BTreeMap::new();
    for (k, v) in vars {
        if k.is_empty() || k.chars().skip(1).any(|c| c == '=') || k.contains('\0') || v.contains('\0') {
            return Err(format!("environment variable {k:?} cannot be passed on Windows"));
        }
        merged.insert(k.to_uppercase(), (k, v));
    }
    let mut block = Vec::new();
    for (k, v) in merged.values() {
        block.extend(k.encode_utf16());
        block.push(u16::from(b'='));
        block.extend(v.encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// The signer pipe's name. Windows' anonymous pipes are one-way, and the
/// runner reads and writes one handle (and opens it overlapped for its
/// timeouts), so the pair is a single-instance duplex named pipe with an
/// unguessable name: `\\.\pipe\tmuxedo-signer-<pid>-<32 hex>`. The app
/// connects the child end itself at once; with one instance allowed, nobody
/// else can connect afterwards.
pub fn signer_pipe_name(pid: u32, random: &[u8; 16]) -> String {
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    format!(r"\\.\pipe\tmuxedo-signer-{pid}-{hex}")
}

/// A SID string as Windows prints it: `S-1-` and dash-separated decimal parts.
pub fn valid_sid(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return false;
    };
    !rest.is_empty()
        && sid.len() <= 184
        && rest
            .split('-')
            .all(|p| !p.is_empty() && p.len() <= 10 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The signer pipe's security descriptor: protected, full access for this
/// user only (no Everyone, no SYSTEM, no Administrators group entry).
pub fn owner_only_sddl(user_sid: &str) -> Result<String, String> {
    if !valid_sid(user_sid) {
        return Err(format!("not a SID: {user_sid:?}"));
    }
    Ok(format!("D:P(A;;GA;;;{user_sid})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The C runtime's argument parser (the reference the quoting must round-trip through).
    fn parse_args(line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            if i >= chars.len() {
                break;
            }
            let mut arg = String::new();
            let mut quoted = false;
            while i < chars.len() && (quoted || (chars[i] != ' ' && chars[i] != '\t')) {
                let mut slashes = 0;
                while i < chars.len() && chars[i] == '\\' {
                    slashes += 1;
                    i += 1;
                }
                if i < chars.len() && chars[i] == '"' {
                    arg.extend(std::iter::repeat_n('\\', slashes / 2));
                    if slashes % 2 == 1 {
                        arg.push('"');
                    } else if quoted && i + 1 < chars.len() && chars[i + 1] == '"' {
                        arg.push('"');
                        i += 1;
                    } else {
                        quoted = !quoted;
                    }
                    i += 1;
                } else {
                    arg.extend(std::iter::repeat_n('\\', slashes));
                    if i < chars.len() && (quoted || (chars[i] != ' ' && chars[i] != '\t')) {
                        arg.push(chars[i]);
                        i += 1;
                    }
                }
            }
            out.push(arg);
        }
        out
    }

    #[test]
    fn spec_for_the_managed_runner() {
        let parent = vec![
            ("Path".to_string(), r"C:\Windows\System32".to_string()),
            ("SystemRoot".into(), r"C:\Windows".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "nope".into()),
            ("TMUXEDO_RUNNER_TOKEN".into(), "stale".into()),
        ];
        let s = runner_spec(
            PathBuf::from(r"C:\Users\a\AppData\Local\tmuxedo\app-0.1.0\tmuxedo-runner.exe"),
            "https://tmuxedo.dev",
            "tmr.LkUp.secret",
            Some(0x1a4),
            &RunnerOptions {
                work_dir: Some(r"C:\work dir".into()),
                observe_only: true,
                allow_user: Some("user_1".into()),
                confirm_timeout: Some(999),
                holder_task: true,
            },
            &parent,
        );
        assert_eq!(
            s.args,
            [
                "run",
                "--managed",
                "--no-start-holder",
                "--work-dir",
                r"C:\work dir",
                "--observe-only",
                "--allow-user",
                "user_1",
                "--confirm-on-mac",
                "--confirm-timeout",
                "300"
            ]
        );
        let get = |n: &str| s.env.iter().rev().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
        assert_eq!(get("TMUXEDO_SIGNER_HANDLE"), Some("420"));
        assert_eq!(get("TMUXEDO_RUNNER_TOKEN"), Some("tmr.LkUp.secret"));
        assert_eq!(get("TMUXEDO_SERVER"), Some("https://tmuxedo.dev"));
        assert_eq!(get("TMUXEDO_LIVE_WINDOWS"), Some("1"));
        // proof:tmuxedo-runner-releases/holder-idle-restart-apps
        assert_eq!(
            get("TMUXEDO_HOLDER_RESTART"),
            Some("task"),
            "the runner restarts an old holder when idle"
        );
        assert_eq!(get("Path"), Some(r"C:\Windows\System32"));
        assert_eq!(
            get("AWS_SECRET_ACCESS_KEY"),
            None,
            "only the pass-through list reaches the runner"
        );
        let none = runner_spec(PathBuf::from("r.exe"), "s", "t", None, &RunnerOptions::default(), &[]);
        assert!(!none
            .env
            .iter()
            .any(|(k, _)| k == "TMUXEDO_SIGNER_HANDLE" || k == "TMUXEDO_HOLDER_RESTART"));
        assert_eq!(none.args, ["run", "--managed", "--no-start-holder"]);
        let odd = RunnerOptions {
            allow_user: Some("--server=evil".into()),
            ..Default::default()
        };
        let odd = runner_spec(PathBuf::from("r.exe"), "s", "t", None, &odd, &[]);
        assert_eq!(
            odd.args,
            ["run", "--managed", "--no-start-holder"],
            "a malformed account id is not passed"
        );
    }

    #[test]
    fn command_lines_round_trip() {
        let hostile = [
            "",
            "plain",
            "two words",
            "tab\there",
            r#"a"b"#,
            r"ends\",
            r"ends\\",
            r#"x\"y"#,
            r"C:\Program Files\x\",
            r#"""#,
            r"\\server\share",
            "trailing ",
            "ünïcödé",
        ];
        let args: Vec<String> = hostile.iter().map(|s| s.to_string()).collect();
        let line = command_line(r"C:\Program Files\tmuxedo\tmuxedo-runner.exe", &args).unwrap();
        let parsed = parse_args(&line);
        assert_eq!(parsed[0], r"C:\Program Files\tmuxedo\tmuxedo-runner.exe");
        assert_eq!(&parsed[1..], &args[..]);
        assert!(command_line(r#"a"b.exe"#, &[]).is_err());
        assert!(command_line("", &[]).is_err());
        assert!(command_line("a.exe", &["nul\0".into()]).is_err());
        assert!(command_line("a.exe", &["x".repeat(MAX_COMMAND_LINE)]).is_err());
    }

    #[test]
    fn signer_pipe_names_and_dacls() {
        let n = signer_pipe_name(4242, &[0xab; 16]);
        assert_eq!(n, format!(r"\\.\pipe\tmuxedo-signer-4242-{}", "ab".repeat(16)));
        assert_eq!(
            owner_only_sddl("S-1-5-21-1-2-3-1001").unwrap(),
            "D:P(A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
        for bad in [
            "",
            "S-1-",
            "S-1-5-",
            "S-1-5-21)(A;;GA;;;WD",
            "WD",
            "s-1-5-18",
            "S-1-5-x",
            "S-1-5-12345678901",
        ] {
            assert!(owner_only_sddl(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn environment_blocks() {
        let b = env_block(&[
            ("b".into(), "2".into()),
            ("PATH".into(), "old".into()),
            ("A".into(), "1".into()),
            ("Path".into(), "new".into()),
            ("=C:".into(), r"C:\x".into()),
        ])
        .unwrap();
        let text = String::from_utf16(&b).unwrap();
        assert_eq!(text, "=C:=C:\\x\0A=1\0b=2\0Path=new\0\0");
        assert_eq!(env_block(&[]).unwrap(), vec![0, 0]);
        assert!(env_block(&[("A=B".into(), "x".into())]).is_err());
        assert!(env_block(&[("".into(), "x".into())]).is_err());
        assert!(env_block(&[("A".into(), "x\0".into())]).is_err());
        assert!(env_block(&[("é=".into(), "x".into())]).is_err());
    }
}
