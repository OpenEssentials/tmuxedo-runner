//! Pure logic for starting children on Windows (docs/design/windows.md §3):
//! the `CreateProcessW` command line, the environment block, finding the
//! program, and what each wire signal means (§3.4). Plain string work,
//! compiled and unit-tested on every OS; `conpty.rs` calls it on Windows.

use super::sig;
use std::io;

/// The longest command line `CreateProcessW` accepts, in UTF-16 units
/// (without the terminating NUL).
pub const MAX_COMMAND_LINE: usize = 32_766;

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// Quote one argument (not the program name) so the C runtime's parser and
/// `CommandLineToArgvW` read it back unchanged: wrapped in quotes when it is
/// empty or holds whitespace or a quote; backslashes doubled only where they
/// precede a quote (or the closing quote).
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

/// The command line for `argv`. The program name is parsed by different
/// rules (no escapes; a quote only opens or closes), so it may not hold a
/// quote and is quoted whole when it has whitespace. NUL is refused anywhere.
pub fn command_line(argv: &[String]) -> io::Result<String> {
    let (prog, args) = argv.split_first().ok_or_else(|| invalid("empty argv"))?;
    if argv.iter().any(|a| a.contains('\0')) {
        return Err(invalid("an argument holds a NUL character"));
    }
    if prog.is_empty() || prog.contains('"') {
        return Err(invalid(format!("program name {prog:?} cannot be passed on Windows")));
    }
    let mut line = String::new();
    if prog.contains([' ', '\t']) {
        line.push('"');
        line.push_str(prog);
        line.push('"');
    } else {
        line.push_str(prog);
    }
    for a in args {
        line.push(' ');
        quote_arg(a, &mut line);
    }
    if line.encode_utf16().count() > MAX_COMMAND_LINE {
        return Err(invalid("command line longer than Windows allows (32766)"));
    }
    Ok(line)
}

/// A `CREATE_UNICODE_ENVIRONMENT` block: `NAME=value\0…\0`, names compared
/// without case (a later entry replaces an earlier one, as `Path` and `PATH`
/// are one variable on Windows) and sorted the way Windows sorts them
/// (case-insensitively). A name may start with `=` (the per-drive current
/// folders, `=C:`) but hold no other `=`; NUL is refused.
pub fn env_block(vars: &[(String, String)]) -> io::Result<Vec<u16>> {
    let mut seen: Vec<(String, &str, &str)> = Vec::with_capacity(vars.len());
    for (k, v) in vars {
        if k.is_empty() || k.chars().skip(1).any(|c| c == '=') || k.contains('\0') || v.contains('\0') {
            return Err(invalid(format!(
                "environment variable {k:?} cannot be passed on Windows"
            )));
        }
        let upper = k.to_uppercase();
        match seen.iter_mut().find(|(u, _, _)| *u == upper) {
            Some(e) => *e = (upper, k, v),
            None => seen.push((upper, k, v)),
        }
    }
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    let mut block = Vec::new();
    for (_, k, v) in &seen {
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

/// A variable of `vars`, by name without case (the last one wins).
pub fn env_get<'a>(vars: &'a [(String, String)], name: &str) -> Option<&'a str> {
    vars.iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// The extensions tried for a bare name, in `PATHEXT`'s default order.
const EXTS: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];

fn has_ext(name: &str) -> bool {
    let base = name.rsplit(['\\', '/']).next().unwrap_or(name);
    base.rfind('.').is_some_and(|i| i > 0)
}

/// A batch file (`.bat`, `.cmd`): started through `cmd.exe` with
/// [`batch_command_line`], never directly.
pub fn is_batch(path: &str) -> bool {
    let l = path.to_ascii_lowercase();
    l.ends_with(".bat") || l.ends_with(".cmd")
}

fn join(dir: &str, name: &str) -> String {
    let d = dir.trim_end_matches(['\\', '/']);
    if d.is_empty() {
        return name.to_string();
    }
    format!("{d}\\{name}")
}

fn is_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with("\\\\")
        || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'))
}

/// The file to start for `prog`, found the way a shell would rather than by
/// `CreateProcessW`'s own search (which looks in the holder's folders first):
/// a name with a folder in it is taken relative to `cwd`; a bare name is
/// looked up in the child's `PATH`. Without an extension, `.com`, `.exe`,
/// `.bat` and `.cmd` are tried in that order. A batch file found here is
/// started through `cmd.exe` (see [`batch_command_line`]).
pub fn resolve_program(
    prog: &str,
    path_var: Option<&str>,
    cwd: Option<&str>,
    is_file: impl Fn(&str) -> bool,
) -> io::Result<String> {
    let candidates = |base: &str| -> Vec<String> {
        let mut c = vec![base.to_string()];
        if !has_ext(base) {
            c.extend(EXTS.iter().map(|e| format!("{base}{e}")));
        }
        c
    };
    let pick = |base: &str| -> Option<String> { candidates(base).into_iter().find(|c| is_file(c)) };
    let found = if prog.contains(['\\', '/', ':']) {
        let base = match cwd {
            Some(d) if !is_absolute(prog) && !prog.contains(':') => join(d, prog),
            _ => prog.to_string(),
        };
        pick(&base)
    } else {
        path_var
            .unwrap_or("")
            .split(';')
            .map(|d| d.trim().trim_matches('"'))
            .filter(|d| !d.is_empty())
            .find_map(|d| pick(&join(d, prog)))
    };
    match found {
        Some(p) => Ok(p),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{prog}: program not found"),
        )),
    }
}

/// The `cmd.exe` that runs batch files: always the one in the system
/// folder (`%SystemRoot%\\System32`), never one found on `PATH` or named by
/// `ComSpec`, which a pane's environment controls.
pub fn cmd_exe(system_root: Option<&str>) -> String {
    let root = system_root
        .map(|r| r.trim_end_matches(['\\', '/']))
        .filter(|r| is_absolute(&format!("{r}\\")) && !r.contains('"'))
        .unwrap_or("C:\\Windows");
    format!("{root}\\System32\\cmd.exe")
}

/// Characters an argument may hold outside quotes on a `cmd.exe` line;
/// every other ASCII symbol (`&|<>^()%!"'` and space among them) makes the
/// argument quoted. A `\\` is safe unquoted.
const BATCH_PLAIN: &str = "#$*+-./:?@\\_";

/// Append one batch-file argument: quoted when it holds anything outside
/// [`BATCH_PLAIN`], is empty or ends in `\\` (so a script's `"%~1"` cannot
/// have its closing quote escaped); a `"` doubled (cmd keeps quote state
/// across `""`), backslashes before a quote doubled for the script's own
/// parser, and `%` written as `%%cd:~,%`: the second half expands to an
/// empty substring of `%CD%`, so `%NAME%` in an argument is never expanded.
/// CR and LF end a cmd line early and are refused.
fn quote_batch_arg(arg: &str, out: &mut String) -> io::Result<()> {
    if arg.contains(['\r', '\n', '\0']) {
        return Err(invalid("a batch file argument cannot hold a line break or NUL"));
    }
    let quote = arg.is_empty()
        || arg.ends_with('\\')
        || arg
            .chars()
            .any(|c| (c.is_ascii() && !c.is_ascii_alphanumeric() && !BATCH_PLAIN.contains(c)) || c.is_control());
    if quote {
        out.push('"');
    }
    let mut slashes = 0usize;
    for c in arg.chars() {
        if c == '\\' {
            slashes += 1;
            out.push(c);
            continue;
        }
        match c {
            '"' => {
                out.extend(std::iter::repeat_n('\\', slashes));
                out.push_str("\"\"");
            }
            '%' => out.push_str("%%cd:~,%"),
            _ => out.push(c),
        }
        slashes = 0;
    }
    if quote {
        out.extend(std::iter::repeat_n('\\', slashes));
        out.push('"');
    }
    Ok(())
}

/// The command line that starts batch file `script` with `args` (§9.3):
/// `cmd.exe /e:ON /v:OFF /d /c ""<script>" <args>"`. `/d` skips AutoRun
/// commands, `/v:OFF` keeps `!` literal, `/e:ON` is what the `%` rule needs;
/// the outer quotes are the pair `/c` strips. The script is the resolved
/// path, so `cmd.exe` does not search for it again.
pub fn batch_command_line(script: &str, args: &[String]) -> io::Result<String> {
    if script.is_empty() || script.contains(['"', '\0', '\r', '\n']) || script.ends_with('\\') {
        return Err(invalid(format!(
            "batch file name {script:?} cannot be passed to cmd.exe"
        )));
    }
    let mut line = String::from("cmd.exe /e:ON /v:OFF /d /c \"\"");
    line.push_str(script);
    line.push('"');
    for a in args {
        line.push(' ');
        quote_batch_arg(a, &mut line)?;
    }
    line.push('"');
    if line.encode_utf16().count() > MAX_COMMAND_LINE {
        return Err(invalid("command line longer than Windows allows (32766)"));
    }
    Ok(line)
}

/// What a wire signal does to a child on Windows (§3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalAction {
    /// Ctrl+C: `0x03` into a pane's input.
    Interrupt,
    /// Close the pseudoconsole, then end the job after a grace period.
    Close,
    /// End the job (the whole tree) now.
    Kill,
}

/// Map a wire signal; anything without a Windows meaning is refused.
pub fn signal_action(signal: i32) -> io::Result<SignalAction> {
    match signal {
        sig::SIGINT => Ok(SignalAction::Interrupt),
        sig::SIGHUP | sig::SIGTERM => Ok(SignalAction::Close),
        sig::SIGKILL => Ok(SignalAction::Kill),
        n => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("{} has no meaning on Windows", super::signal_name(n)),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(args: &[&str]) -> String {
        command_line(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    /// The reference parser for arguments after the program name (the rules
    /// `CommandLineToArgvW` documents), to check quoting round-trips.
    fn parse_args(s: &str) -> Vec<String> {
        let mut out = Vec::new();
        let c: Vec<char> = s.chars().collect();
        let mut i = 0;
        loop {
            while i < c.len() && (c[i] == ' ' || c[i] == '\t') {
                i += 1;
            }
            if i >= c.len() {
                return out;
            }
            let mut cur = String::new();
            let mut quoted = false;
            while i < c.len() {
                if !quoted && (c[i] == ' ' || c[i] == '\t') {
                    break;
                }
                if c[i] == '\\' {
                    let mut n = 0;
                    while i < c.len() && c[i] == '\\' {
                        n += 1;
                        i += 1;
                    }
                    if i < c.len() && c[i] == '"' {
                        cur.extend(std::iter::repeat_n('\\', n / 2));
                        if n % 2 == 1 {
                            cur.push('"');
                            i += 1;
                        }
                    } else {
                        cur.extend(std::iter::repeat_n('\\', n));
                    }
                    continue;
                }
                if c[i] == '"' {
                    if quoted && i + 1 < c.len() && c[i + 1] == '"' {
                        cur.push('"');
                        i += 2;
                        continue;
                    }
                    quoted = !quoted;
                    i += 1;
                    continue;
                }
                cur.push(c[i]);
                i += 1;
            }
            out.push(cur);
        }
    }

    #[test]
    fn plain_arguments_are_left_alone() {
        assert_eq!(line(&["claude", "--resume", "abc"]), "claude --resume abc");
        assert_eq!(line(&["C:\\bin\\x.exe", "a\\b"]), "C:\\bin\\x.exe a\\b");
    }

    #[test]
    fn quoting_round_trips() {
        let cases = [
            "",
            "two words",
            "tab\there",
            "say \"hi\"",
            "trailing\\",
            "trailing slash and space \\",
            "C:\\Program Files\\",
            "a\\\\\"b",
            "\\\\server\\share\\x y",
            "\"",
            "\\\"",
            "über ünïcode",
        ];
        for a in cases {
            let l = line(&["p", a]);
            assert_eq!(parse_args(&l[2..]), vec![a.to_string()], "{a:?} -> {l:?}");
        }
        let all: Vec<&str> = cases.to_vec();
        let mut argv = vec!["p"];
        argv.extend(&all);
        let l = line(&argv);
        assert_eq!(parse_args(&l[2..]), all);
    }

    #[test]
    fn specific_quoting() {
        assert_eq!(line(&["p", ""]), "p \"\"");
        assert_eq!(line(&["p", "a b\\"]), "p \"a b\\\\\"");
        assert_eq!(line(&["p", "a\"b"]), "p \"a\\\"b\"");
        assert_eq!(
            line(&["C:\\Program Files\\x.exe", "y"]),
            "\"C:\\Program Files\\x.exe\" y"
        );
    }

    #[test]
    fn bad_command_lines_are_refused() {
        let v = |a: &[&str]| command_line(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(v(&[]).is_err());
        assert!(v(&[""]).is_err());
        assert!(v(&["a\"b"]).is_err());
        assert!(v(&["p", "nul\0"]).is_err());
        let long = "x".repeat(MAX_COMMAND_LINE);
        assert!(v(&["p", &long]).is_err());
        assert!(v(&["p", &"x".repeat(MAX_COMMAND_LINE - 2)]).is_ok());
    }

    fn block_str(b: &[u16]) -> String {
        String::from_utf16(b).unwrap()
    }

    #[test]
    fn env_block_is_sorted_without_case_and_double_terminated() {
        let vars = vec![
            ("b".to_string(), "2".to_string()),
            ("A".to_string(), "1".to_string()),
            ("=C:".to_string(), "C:\\x".to_string()),
            ("c".to_string(), "".to_string()),
        ];
        let b = env_block(&vars).unwrap();
        assert_eq!(block_str(&b), "=C:=C:\\x\0A=1\0b=2\0c=\0\0");
    }

    #[test]
    fn env_block_merges_names_that_differ_in_case() {
        let vars = vec![
            ("Path".to_string(), "C:\\old".to_string()),
            ("HOME".to_string(), "h".to_string()),
            ("PATH".to_string(), "C:\\new".to_string()),
        ];
        assert_eq!(block_str(&env_block(&vars).unwrap()), "HOME=h\0PATH=C:\\new\0\0");
        assert_eq!(env_get(&vars, "path"), Some("C:\\new"));
        assert_eq!(env_get(&vars, "nope"), None);
    }

    #[test]
    fn env_block_empty_and_refusals() {
        assert_eq!(env_block(&[]).unwrap(), vec![0, 0]);
        for (k, v) in [("", "x"), ("A=B", "x"), ("A\0", "x"), ("A", "x\0y")] {
            assert!(env_block(&[(k.into(), v.into())]).is_err(), "{k:?}={v:?}");
        }
        assert!(env_block(&[("Ünï".into(), "ç".into())]).is_ok());
    }

    #[test]
    fn programs_are_found_on_the_path_with_an_extension() {
        let files = [
            "C:\\tools\\git.exe",
            "C:\\bin\\claude.exe",
            "C:\\bin\\claude.cmd",
            "C:\\w\\run.cmd",
        ];
        let is = |p: &str| files.contains(&p);
        let path = Some("C:\\none;\"C:\\tools\";;C:\\bin\\");
        assert_eq!(resolve_program("git", path, None, is).unwrap(), "C:\\tools\\git.exe");
        assert_eq!(
            resolve_program("claude", path, None, is).unwrap(),
            "C:\\bin\\claude.exe"
        );
        assert_eq!(
            resolve_program("git.exe", path, None, is).unwrap(),
            "C:\\tools\\git.exe"
        );
        let e = resolve_program("nope", path, None, is).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(resolve_program("git", None, None, is).is_err());
        let p = resolve_program("run", Some("C:\\w"), None, is).unwrap();
        assert_eq!(p, "C:\\w\\run.cmd");
        assert!(is_batch(&p) && is_batch("X.BAT") && !is_batch("x.exe"));
    }

    #[test]
    fn programs_with_a_folder_are_taken_as_given_or_from_cwd() {
        let files = ["C:\\tools\\git.exe", "C:\\w\\sub\\x.exe"];
        let is = |p: &str| files.contains(&p);
        assert_eq!(
            resolve_program("C:\\tools\\git", None, None, is).unwrap(),
            "C:\\tools\\git.exe"
        );
        assert_eq!(
            resolve_program("sub\\x", None, Some("C:\\w\\"), is).unwrap(),
            "C:\\w\\sub\\x.exe"
        );
        assert_eq!(
            resolve_program(".\\sub\\x.exe", None, Some("C:\\w"), |p| p == "C:\\w\\.\\sub\\x.exe").unwrap(),
            "C:\\w\\.\\sub\\x.exe"
        );
        assert!(resolve_program("C:\\tools\\nope", None, None, is).is_err());
    }

    fn bat(script: &str, args: &[&str]) -> io::Result<String> {
        batch_command_line(script, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn batch_files_go_through_cmd_with_safe_quoting() {
        let pre = "cmd.exe /e:ON /v:OFF /d /c \"\"C:\\n\\npm.cmd\"";
        let l = |a: &[&str]| bat("C:\\n\\npm.cmd", a).unwrap();
        assert_eq!(l(&[]), format!("{pre}\""));
        assert_eq!(l(&["install", "-g", "a/b@1.2"]), format!("{pre} install -g a/b@1.2\""));
        assert_eq!(l(&[""]), format!("{pre} \"\"\""));
        assert_eq!(l(&["a b"]), format!("{pre} \"a b\"\""));
        assert_eq!(l(&["a&calc"]), format!("{pre} \"a&calc\"\""));
        assert_eq!(l(&["x\"&calc"]), format!("{pre} \"x\"\"&calc\"\""));
        assert_eq!(l(&["%PATH%"]), format!("{pre} \"%%cd:~,%PATH%%cd:~,%\"\""));
        assert_eq!(l(&["dir\\"]), format!("{pre} \"dir\\\\\"\""));
        assert_eq!(l(&["a\\\"b"]), format!("{pre} \"a\\\\\"\"b\"\""));
        assert_eq!(l(&["C:\\x\\y"]), format!("{pre} C:\\x\\y\""));
        assert_eq!(l(&["!x!", "^|<>()"]), format!("{pre} \"!x!\" \"^|<>()\"\""));
        assert_eq!(l(&["ünï"]), format!("{pre} ünï\""));
    }

    /// Every quote a batch argument adds is balanced, so cmd's metacharacters
    /// (`& | < > ^ ( )`) always fall inside quotes and are never run.
    #[test]
    fn batch_metacharacters_stay_inside_quotes() {
        for a in ["a&b", "\"&b", "\"\"&b", "x\"y\"&z", "\\\"&b", "a\\", "|", "\"", "\"^\""] {
            let line = bat("C:\\x.bat", &[a]).unwrap();
            // `/c` strips the first and last quote; walk the rest as cmd does.
            let rest = &line[line.find("/c ").unwrap() + 3..];
            assert!(rest.starts_with('"') && rest.ends_with('"'), "{line}");
            let rest = &rest[1..rest.len() - 1];
            let mut quoted = false;
            for c in rest.chars() {
                if c == '"' {
                    quoted = !quoted;
                } else if "&|<>^()".contains(c) {
                    assert!(quoted, "{a:?}: {c:?} outside quotes in {line}");
                }
            }
            assert!(!quoted, "{a:?}: unbalanced quotes in {line}");
        }
    }

    #[test]
    fn batch_refusals() {
        assert!(bat("C:\\x.cmd", &["a\nb"]).is_err());
        assert!(bat("C:\\x.cmd", &["a\rb"]).is_err());
        assert!(bat("C:\\x.cmd", &["a\0b"]).is_err());
        assert!(bat("C:\\a\"b.cmd", &[]).is_err());
        assert!(bat("C:\\dir\\", &[]).is_err());
        assert!(bat("", &[]).is_err());
        assert!(bat("C:\\x.cmd", &[&"y".repeat(MAX_COMMAND_LINE)]).is_err());
    }

    #[test]
    fn cmd_is_the_system_one() {
        assert_eq!(cmd_exe(Some("C:\\Windows")), "C:\\Windows\\System32\\cmd.exe");
        assert_eq!(cmd_exe(Some("D:\\WIN\\")), "D:\\WIN\\System32\\cmd.exe");
        for bad in [None, Some(""), Some("Windows"), Some("C:\\a\"b")] {
            assert_eq!(cmd_exe(bad), "C:\\Windows\\System32\\cmd.exe", "{bad:?}");
        }
    }

    #[test]
    fn signals_map_as_the_design_says() {
        assert_eq!(signal_action(sig::SIGINT).unwrap(), SignalAction::Interrupt);
        assert_eq!(signal_action(sig::SIGHUP).unwrap(), SignalAction::Close);
        assert_eq!(signal_action(sig::SIGTERM).unwrap(), SignalAction::Close);
        assert_eq!(signal_action(sig::SIGKILL).unwrap(), SignalAction::Kill);
        for n in [0, sig::SIGPIPE, 10, 28] {
            let e = signal_action(n).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        }
        assert_eq!(
            signal_action(sig::SIGPIPE).unwrap_err().to_string(),
            "SIGPIPE has no meaning on Windows"
        );
    }
}
