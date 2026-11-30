//! The terminal's foreground job, and a process's cwd and tty
//! (docs/design/agent-detection.md §8.2, §12).

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
use linux as imp;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
use macos as imp;
#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
use windows as imp;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    pub fn foreground_job(_: u32) -> Option<super::Job> {
        None
    }
    pub fn cwd(_: u32) -> Option<String> {
        None
    }
    pub fn tty(_: u32) -> Option<String> {
        None
    }
    pub fn parent(_: u32) -> Option<u32> {
        None
    }
    pub fn process(_: u32) -> Option<super::Process> {
        None
    }
}

/// A process's parent pid (Linux `/proc/<pid>/stat`, macOS `proc_pidinfo`).
pub fn parent(pid: u32) -> Option<u32> {
    imp::parent(pid)
}

/// One process's name and argv.
pub fn process(pid: u32) -> Option<Process> {
    imp::process(pid)
}

/// One process of a foreground job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    /// The kernel's short name (`comm`).
    pub name: String,
    /// Empty when unreadable.
    pub argv: Vec<String>,
}

/// The terminal's foreground process group: every process in it, by pid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub pgid: u32,
    pub processes: Vec<Process>,
}

/// The foreground job of the terminal whose session leader (the pane's shell) is `shell_pid`.
pub fn foreground_job(shell_pid: u32) -> Option<Job> {
    imp::foreground_job(shell_pid)
}

/// How long [`foreground_job_cached`] follows a group from its last answer
/// before it scans every process again.
pub const FULL_SCAN_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// What [`foreground_job_cached`] remembers about one shell between calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobCache {
    pub pgid: Option<u32>,
    pub pids: Vec<u32>,
    pub full_at: Option<std::time::Instant>,
}

/// [`foreground_job`] for a caller that asks again and again (the runner,
/// every 400 ms per pane). On Linux a fresh answer scans all of `/proc`; this
/// follows the group from the last answer instead (`linux::Procfs::foreground_job_cached`).
/// Elsewhere the lookup is already per group and this is [`foreground_job`].
pub fn foreground_job_cached(shell_pid: u32, cache: &mut JobCache, now: std::time::Instant) -> Option<Job> {
    #[cfg(target_os = "linux")]
    return imp::foreground_job_cached(shell_pid, cache, now);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cache, now);
        imp::foreground_job(shell_pid)
    }
}

/// A process's working directory.
pub fn cwd(pid: u32) -> Option<String> {
    imp::cwd(pid)
}

/// The terminal device on a process's standard input.
pub fn tty(pid: u32) -> Option<String> {
    imp::tty(pid)
}

/// argv from a macOS `KERN_PROCARGS2` buffer: a native-endian `int argc`, the exec
/// path, NUL padding, then `argc` NUL-terminated strings (then the environment).
/// Compiled everywhere so its tests run on every platform.
pub fn parse_procargs2(buf: &[u8]) -> Vec<String> {
    let Some((head, rest)) = buf.split_first_chunk::<4>() else {
        return vec![];
    };
    let argc = usize::try_from(i32::from_ne_bytes(*head)).unwrap_or(0);
    let Some(path_end) = rest.iter().position(|&b| b == 0) else {
        return vec![];
    };
    let rest = &rest[path_end..];
    let Some(start) = rest.iter().position(|&b| b != 0) else {
        return vec![];
    };
    rest[start..]
        .split(|&b| b == 0)
        .take(argc)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect()
}

/// A Windows command line split into argv, as the C runtime splits it
/// (docs/design/windows.md §9.4): the program name runs to the next space,
/// or between quotes without escapes; then words split on spaces and tabs,
/// quotes group, `2n` backslashes before a quote are `n` and the quote
/// counts, `2n+1` are `n` and a literal quote, other backslashes are
/// literal, and `""` inside quotes is a literal quote. Compiled everywhere
/// so its tests run on every platform.
pub fn parse_command_line(line: &str) -> Vec<String> {
    let mut out = vec![];
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    // The program name.
    let mut prog = String::new();
    if chars.first() == Some(&'"') {
        i = 1;
        while i < chars.len() && chars[i] != '"' {
            prog.push(chars[i]);
            i += 1;
        }
        i += 1;
    } else {
        while i < chars.len() && chars[i] != ' ' && chars[i] != '\t' {
            prog.push(chars[i]);
            i += 1;
        }
    }
    if prog.is_empty() && chars.is_empty() {
        return out;
    }
    out.push(prog);
    loop {
        while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        if i >= chars.len() {
            return out;
        }
        let mut word = String::new();
        let mut quoted = false;
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' {
                let start = i;
                while i < chars.len() && chars[i] == '\\' {
                    i += 1;
                }
                let n = i - start;
                if chars.get(i) == Some(&'"') {
                    word.extend(std::iter::repeat_n('\\', n / 2));
                    if n % 2 == 1 {
                        word.push('"');
                        i += 1;
                    }
                } else {
                    word.extend(std::iter::repeat_n('\\', n));
                }
                continue;
            }
            if c == '"' {
                if quoted && chars.get(i + 1) == Some(&'"') {
                    word.push('"');
                    i += 2;
                    continue;
                }
                quoted = !quoted;
                i += 1;
                continue;
            }
            if !quoted && (c == ' ' || c == '\t') {
                break;
            }
            word.push(c);
            i += 1;
        }
        out.push(word);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))] // the tests themselves are not product code
mod tests {
    use super::*;

    #[test]
    fn windows_command_lines_split_as_the_c_runtime_does() {
        let p = |s: &str| parse_command_line(s);
        assert_eq!(
            p(r#""C:\Program Files\nodejs\node.exe" C:\npm\node_modules\@anthropic-ai\claude-code\cli.js --resume"#),
            [
                r"C:\Program Files\nodejs\node.exe",
                r"C:\npm\node_modules\@anthropic-ai\claude-code\cli.js",
                "--resume"
            ]
        );
        // The program name takes no escapes.
        assert_eq!(p(r#""C:\a\"b c"#), [r"C:\a\", "b", "c"]);
        assert_eq!(p("node.exe  a\tb "), ["node.exe", "a", "b"]);
        assert_eq!(p(r#"x "a b" c"d e"f"#), ["x", "a b", "cd ef"]);
        assert_eq!(
            p(r#"x a\\"b c" d"#),
            ["x", r"a\b c", "d"],
            "2n backslashes, then a quote"
        );
        assert_eq!(p(r#"x a\\\"b"#), ["x", r#"a\"b"#], "2n+1: a literal quote");
        assert_eq!(p(r#"x a\\b \\"#), ["x", r"a\\b", r"\\"], "not before a quote: literal");
        assert_eq!(p(r#"x "a""b" """#), ["x", r#"a"b"#, ""]);
        assert_eq!(p(r#"x """#), ["x", ""]);
        assert!(p("").is_empty());
        assert_eq!(p(" x"), ["", "x"], "an empty program name");
        assert_eq!(p("x\ty"), ["x", "y"], "a tab ends the program name");
        assert_eq!(p(r#""C:\a b"#), [r"C:\a b"], "an unterminated quoted program name");
    }

    fn buf(argc: i32, body: &[u8]) -> Vec<u8> {
        let mut b = argc.to_ne_bytes().to_vec();
        b.extend_from_slice(body);
        b
    }

    #[test]
    fn procargs2_reads_argc_strings_after_the_exec_path() {
        let b = buf(2, b"/usr/bin/claude\0\0\0\0claude\0--resume\0HOME=/x\0");
        assert_eq!(parse_procargs2(&b), ["claude", "--resume"]);
        let one = buf(1, b"/bin/sh\0sh\0");
        assert_eq!(parse_procargs2(&one), ["sh"]);
    }

    #[test]
    fn procargs2_survives_junk() {
        assert!(parse_procargs2(&[]).is_empty());
        assert!(parse_procargs2(&[1, 0]).is_empty());
        assert!(parse_procargs2(&buf(1, b"no-nul")).is_empty());
        assert!(parse_procargs2(&buf(1, b"/path\0\0\0")).is_empty(), "padding only");
        assert!(parse_procargs2(&buf(-3, b"/p\0a\0")).is_empty());
        assert_eq!(
            parse_procargs2(&buf(5, b"/p\0a\0b")),
            ["a", "b"],
            "fewer strings than argc"
        );
    }

    #[test]
    fn this_process_is_visible() {
        let me = std::process::id();
        let dir = cwd(me).expect("own cwd");
        assert_eq!(
            std::path::Path::new(&dir),
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        assert!(cwd(u32::MAX).is_none());
        assert!(tty(u32::MAX).is_none());
        assert!(foreground_job(u32::MAX).is_none());
        let mut cache = JobCache::default();
        assert!(foreground_job_cached(u32::MAX, &mut cache, std::time::Instant::now()).is_none());
        assert_eq!(cache, JobCache::default());
        // Parents and processes (the runner's hook ancestry check).
        assert!(parent(me).is_some());
        assert_eq!(process(me).map(|p| p.pid), Some(me));
        assert!(parent(u32::MAX).is_none());
        assert!(process(u32::MAX).is_none());
    }
}
