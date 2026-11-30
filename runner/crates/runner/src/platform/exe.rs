//! What counts as a program file, and the names a bare program name is
//! looked up by (docs/design/windows.md §9.3). Unix: the execute bits, and
//! the name as given. Windows: the extension, by `PATHEXT` (`.COM;.EXE;
//! .BAT;.CMD` when unset), and a bare name is tried with each extension in
//! that order, as `cmd.exe` does. Pure logic, tested on every OS.

/// `PATHEXT` as a list of lower-case extensions with their dot. Empty or
/// malformed entries are dropped; unset or empty means the default.
pub fn pathext_list(pathext: Option<&str>) -> Vec<String> {
    let parsed: Vec<String> = pathext
        .unwrap_or("")
        .split(';')
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| e.len() > 1 && e.starts_with('.') && !e[1..].contains(['.', '\\', '/', ':']))
        .collect();
    if parsed.is_empty() {
        return [".com", ".exe", ".bat", ".cmd"].map(String::from).to_vec();
    }
    let mut out: Vec<String> = Vec::new();
    for e in parsed {
        if !out.contains(&e) {
            out.push(e);
        }
    }
    out
}

/// Does `file_name` end in one of `exts` (case-insensitive)?
pub fn has_pathext(file_name: &str, exts: &[String]) -> bool {
    let lower = file_name.to_ascii_lowercase();
    exts.iter()
        .any(|e| lower.len() > e.len() && lower.ends_with(e.as_str()))
}

/// The file names a bare `name` is looked up by in each folder: the name
/// itself when it already has a program extension, else the name with
/// each extension in order.
pub fn candidates(name: &str, exts: &[String]) -> Vec<String> {
    if has_pathext(name, exts) {
        return vec![name.to_string()];
    }
    exts.iter().map(|e| format!("{name}{e}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pathext_is_read_and_defaults_when_unset() {
        assert_eq!(pathext_list(None), [".com", ".exe", ".bat", ".cmd"]);
        assert_eq!(pathext_list(Some("")), [".com", ".exe", ".bat", ".cmd"]);
        assert_eq!(
            pathext_list(Some(".COM;.EXE;.BAT;.CMD;.VBS;.JS;.WS;.MSC;.PY;.PYW")),
            [".com", ".exe", ".bat", ".cmd", ".vbs", ".js", ".ws", ".msc", ".py", ".pyw"]
        );
        // Junk entries are dropped, duplicates kept once, order kept.
        assert_eq!(
            pathext_list(Some(" .Exe ;;exe;.;..x;.a\\b;.EXE;.cmd")),
            [".exe", ".cmd"]
        );
    }

    #[test]
    fn a_program_file_is_known_by_its_extension() {
        let exts = pathext_list(None);
        for n in ["claude.exe", "CLAUDE.EXE", "npm.cmd", "x.Bat", "a.com"] {
            assert!(has_pathext(n, &exts), "{n}");
        }
        for n in ["claude", "notes.txt", ".exe", "exe", "claude.exe.txt", "script.ps1"] {
            assert!(!has_pathext(n, &exts), "{n}");
        }
    }

    #[test]
    fn a_bare_name_is_tried_with_each_extension() {
        let exts = pathext_list(None);
        assert_eq!(
            candidates("claude", &exts),
            ["claude.com", "claude.exe", "claude.bat", "claude.cmd"]
        );
        assert_eq!(candidates("claude.EXE", &exts), ["claude.EXE"]);
        assert_eq!(
            candidates("tool.v2", &exts),
            ["tool.v2.com", "tool.v2.exe", "tool.v2.bat", "tool.v2.cmd"]
        );
    }
}
