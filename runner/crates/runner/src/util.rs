//! Small helpers with no better home: time formatting, host facts, tokens.

use base64::Engine;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Days since 1970-01-01 → (year, month, day) (Howard Hinnant's civil_from_days).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// RFC 3339 UTC with milliseconds, e.g. `2026-10-02T10:00:00.123Z`.
pub fn iso(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60,
        ms % 1000
    )
}

pub fn iso_now() -> String {
    iso(now_ms())
}

pub fn hostname() -> String {
    crate::platform::hostname().unwrap_or_else(|| "unknown".into())
}

/// `linux` / `darwin`, as used in download names and the manifest.
pub fn os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        o => o,
    }
}

pub fn arch_name() -> &'static str {
    std::env::consts::ARCH
}

/// Manifest key / download suffix, e.g. `linux-x86_64`.
pub fn platform_key() -> String {
    format!("{}-{}", os_name(), arch_name())
}

/// The user's login shell: `$SHELL`, else the passwd entry, else `/bin/sh`.
#[cfg_attr(windows, allow(dead_code))]
pub fn login_shell() -> String {
    if let Ok(s) = std::env::var("SHELL") {
        if !s.is_empty() {
            return s;
        }
    }
    crate::platform::passwd_shell().unwrap_or_else(|| "/bin/sh".into())
}

/// A new pane's shell and its arguments. Unix: the login shell with `-l`.
/// Windows (docs/design/windows.md §9.2): PowerShell 7 when installed, else
/// Windows PowerShell 5.1, which is always present; neither takes `-l`.
pub fn login_shell_argv() -> Vec<String> {
    #[cfg(unix)]
    {
        vec![login_shell(), "-l".into()]
    }
    #[cfg(windows)]
    {
        let var = |k: &str| std::env::var(k).ok();
        windows_shell_argv(
            var("PATH").as_deref(),
            var("ProgramFiles").as_deref(),
            var("SystemRoot").as_deref(),
            |p| std::path::Path::new(p).is_file(),
        )
    }
}

/// The pure half of [`login_shell_argv`] on Windows: `pwsh.exe` on `PATH`,
/// then in its default install folder, else `powershell.exe` from the system
/// folder (never one found on `PATH`).
#[cfg_attr(unix, allow(dead_code))]
pub fn windows_shell_argv(
    path_var: Option<&str>,
    program_files: Option<&str>,
    system_root: Option<&str>,
    is_file: impl Fn(&str) -> bool,
) -> Vec<String> {
    let join = |d: &str, rest: &str| format!("{}\\{rest}", d.trim().trim_matches('"').trim_end_matches(['\\', '/']));
    let on_path = path_var
        .unwrap_or("")
        .split(';')
        .filter(|d| !d.trim().trim_matches('"').is_empty())
        .map(|d| join(d, "pwsh.exe"));
    let installed = program_files.map(|p| join(p, "PowerShell\\7\\pwsh.exe"));
    let shell = on_path.chain(installed).find(|p| is_file(p)).unwrap_or_else(|| {
        let root = system_root
            .filter(|r| r.len() >= 2 && r.as_bytes()[1] == b':')
            .unwrap_or("C:\\Windows");
        join(root, "System32\\WindowsPowerShell\\v1.0\\powershell.exe")
    });
    vec![shell, "-NoLogo".into()]
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    getrandom::getrandom(&mut b).expect("OS random source");
    b
}

pub fn b64url(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

pub fn random_id() -> String {
    hex::encode(random_bytes(12))
}

/// `claude --version` → `2.1.288`, if Claude Code is installed (the Claude
/// plugin's `agent.version_cmd`, run with its scrubbed env).
pub async fn claude_version() -> Option<String> {
    crate::plugin::agent_version(crate::plugin::claude()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_formats() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(1_790_000_000_123), "2026-09-21T14:13:20.123Z");
        assert_eq!(iso(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn windows_shell_prefers_pwsh_then_windows_powershell() {
        let files = ["C:\\tools\\pwsh.exe", "C:\\Program Files\\PowerShell\\7\\pwsh.exe"];
        let is = |p: &str| files.contains(&p);
        let a = windows_shell_argv(Some("C:\\x;\"C:\\tools\\\";;"), None, None, is);
        assert_eq!(a, vec!["C:\\tools\\pwsh.exe".to_string(), "-NoLogo".into()]);
        let a = windows_shell_argv(Some("C:\\x"), Some("C:\\Program Files"), None, is);
        assert_eq!(a[0], "C:\\Program Files\\PowerShell\\7\\pwsh.exe");
        let a = windows_shell_argv(None, None, Some("D:\\WIN\\"), |_| false);
        assert_eq!(a[0], "D:\\WIN\\System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        let a = windows_shell_argv(Some("C:\\x"), None, Some("relative"), |_| false);
        assert_eq!(a[0], "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        assert!(!a.contains(&"-l".to_string()));
    }
}
