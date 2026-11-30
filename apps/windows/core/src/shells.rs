//! The "new session" sheet's shells (windows.md §9.2, §11.4): PowerShell,
//! Command Prompt, Git Bash when found, one row per WSL distribution.
//!
//! The runner's `workspace.create` starts its login shell (PowerShell 7, else
//! Windows PowerShell) unless it is given a `program`: then the chosen shell
//! is the pane's own process (no PowerShell underneath it, nothing typed). The
//! argument vectors are built here from names checked first (a distribution
//! name is a word, a path comes from the app's own search), and the UI only
//! ever sends back an id from the list the app offered.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellChoice {
    /// The runner's own: PowerShell 7 if installed, else Windows PowerShell.
    Default,
    /// Windows PowerShell 5.1, offered when PowerShell 7 is the default.
    WindowsPowerShell,
    Cmd,
    /// Git for Windows' `bash.exe`.
    GitBash(String),
    /// `wsl.exe -d <name>`.
    Wsl(String),
}

/// What the sheet shows for one choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    pub id: String,
    pub label: String,
    /// "Linux" for a WSL distribution, else "Windows".
    pub group: &'static str,
}

impl ShellChoice {
    pub fn id(&self) -> String {
        match self {
            ShellChoice::Default => "default".into(),
            ShellChoice::WindowsPowerShell => "powershell5".into(),
            ShellChoice::Cmd => "cmd".into(),
            ShellChoice::GitBash(_) => "gitbash".into(),
            ShellChoice::Wsl(d) => format!("wsl:{d}"),
        }
    }

    pub fn label(&self) -> String {
        match self {
            ShellChoice::Default => "PowerShell".into(),
            ShellChoice::WindowsPowerShell => "Windows PowerShell".into(),
            ShellChoice::Cmd => "Command Prompt".into(),
            ShellChoice::GitBash(_) => "Git Bash".into(),
            ShellChoice::Wsl(d) => d.clone(),
        }
    }

    pub fn offer(&self) -> Offer {
        Offer {
            id: self.id(),
            label: self.label(),
            group: if matches!(self, ShellChoice::Wsl(_)) {
                "Linux"
            } else {
                "Windows"
            },
        }
    }

    /// `workspace.create`'s `program`: the pane's own process, by full path
    /// (`system_root` is `%SystemRoot%`), or None for the runner's default.
    pub fn program(&self, system_root: &str) -> Option<Vec<String>> {
        let sys = |rest: &str| format!("{}\\{rest}", system_root.trim_end_matches('\\'));
        match self {
            ShellChoice::Default => None,
            ShellChoice::WindowsPowerShell => Some(vec![
                sys(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
                "-NoLogo".into(),
            ]),
            ShellChoice::Cmd => Some(vec![sys(r"System32\cmd.exe")]),
            ShellChoice::GitBash(p) => Some(vec![p.clone(), "--login".into(), "-i".into()]),
            ShellChoice::Wsl(d) => Some(vec![sys(r"System32\wsl.exe"), "-d".into(), d.clone()]),
        }
    }
}

/// A WSL distribution name as `wsl.exe` registers it: letters, digits, `.`, `_`, `-`.
pub fn valid_distro(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Distributions only tools use, not people.
const HIDDEN_DISTROS: &[&str] = &[
    "docker-desktop",
    "docker-desktop-data",
    "rancher-desktop",
    "rancher-desktop-data",
];

/// `wsl.exe -l -q`'s output (UTF-16LE, sometimes with a BOM; UTF-8 on some
/// builds) → distribution names. A message instead of a list ("no installed
/// distributions") yields nothing: it is not a valid name.
pub fn parse_wsl_list(out: &[u8]) -> Vec<String> {
    let text = if out.len() >= 2 && out.len() % 2 == 0 && out.chunks(2).any(|c| c[1] == 0) {
        let units: Vec<u16> = out.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(out).into_owned()
    };
    let mut seen = Vec::new();
    for l in text.lines() {
        let n = l.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == '\0');
        if valid_distro(n) && !HIDDEN_DISTROS.iter().any(|h| h.eq_ignore_ascii_case(n)) && !seen.iter().any(|s| s == n)
        {
            seen.push(n.to_string());
        }
    }
    seen
}

/// The sheet's rows, in order.
pub fn offered(pwsh_installed: bool, git_bash: Option<&str>, wsl: &[String]) -> Vec<ShellChoice> {
    let mut v = vec![ShellChoice::Default];
    if pwsh_installed {
        v.push(ShellChoice::WindowsPowerShell);
    }
    v.push(ShellChoice::Cmd);
    if let Some(p) = git_bash.filter(|p| !p.is_empty() && !p.contains(['\r', '\n', '\0'])) {
        v.push(ShellChoice::GitBash(p.into()));
    }
    v.extend(wsl.iter().filter(|d| valid_distro(d)).cloned().map(ShellChoice::Wsl));
    v
}

/// The choice the UI picked, only from what was offered.
pub fn pick(offered: &[ShellChoice], id: &str) -> Option<ShellChoice> {
    offered.iter().find(|c| c.id() == id).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str, bom: bool) -> Vec<u8> {
        let mut v: Vec<u8> = if bom { vec![0xff, 0xfe] } else { vec![] };
        v.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
        v
    }

    #[test]
    fn wsl_lists_in_both_encodings() {
        let names = ["Ubuntu-22.04", "Debian"];
        assert_eq!(
            parse_wsl_list(&utf16("Ubuntu-22.04\r\nDebian\r\ndocker-desktop\r\n\r\n", true)),
            names
        );
        assert_eq!(
            parse_wsl_list(&utf16("Ubuntu-22.04\r\nDebian\r\nDebian\r\n", false)),
            names
        );
        assert_eq!(parse_wsl_list(b"Ubuntu-22.04\nDebian\n"), names);
        let msg = "Windows Subsystem for Linux has no installed distributions.\r\n";
        assert!(parse_wsl_list(&utf16(msg, false)).is_empty());
        assert!(parse_wsl_list(b"").is_empty());
    }

    #[test]
    fn each_shell_is_the_pane_s_own_program() {
        let sr = r"C:\Windows";
        assert_eq!(
            ShellChoice::Wsl("Ubuntu".into()).program(sr).unwrap(),
            [r"C:\Windows\System32\wsl.exe", "-d", "Ubuntu"]
        );
        assert_eq!(
            ShellChoice::GitBash(r"C:\Program Files\Git\bin\bash.exe".into())
                .program(sr)
                .unwrap(),
            [r"C:\Program Files\Git\bin\bash.exe", "--login", "-i"]
        );
        assert_eq!(
            ShellChoice::Cmd.program(r"D:\Win\").unwrap(),
            [r"D:\Win\System32\cmd.exe"]
        );
        assert_eq!(
            ShellChoice::WindowsPowerShell.program(sr).unwrap(),
            [r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe", "-NoLogo"]
        );
        assert_eq!(ShellChoice::Default.program(sr), None);
        // Nothing is typed into a shell, so a name never reaches a parser; names are checked anyway.
        assert!(!valid_distro("x; calc"));
        assert!(!valid_distro("$(calc)"));
    }

    #[test]
    fn offers_and_picks() {
        let o = offered(
            true,
            Some(r"C:\Git\bin\bash.exe"),
            &["Ubuntu".into(), "bad name".into()],
        );
        let ids: Vec<_> = o.iter().map(ShellChoice::id).collect();
        assert_eq!(ids, ["default", "powershell5", "cmd", "gitbash", "wsl:Ubuntu"]);
        assert_eq!(o[4].offer().group, "Linux");
        assert_eq!(pick(&o, "wsl:Ubuntu"), Some(ShellChoice::Wsl("Ubuntu".into())));
        assert_eq!(pick(&o, "wsl:Other"), None);
        let o = offered(false, Some("a\nb"), &[]);
        assert_eq!(o.iter().map(ShellChoice::id).collect::<Vec<_>>(), ["default", "cmd"]);
    }
}
