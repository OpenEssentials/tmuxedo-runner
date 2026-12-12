//! The terminal holder's logon task in the app-supervised layout (windows.md
//! §3.2, §5, §20.4): the app supervises the runner itself, and only the holder
//! is a per-user logon task, `\tmuxedo\holder`, so the panes outlive the app,
//! the runner and their updates.
//!
//! The holder runs from its own copy of the runner binary,
//! `%LOCALAPPDATA%\tmuxedo\holder\<holderBuild>\tmuxedo-runner.exe`, copied
//! when `holderBuild` changes: an app update never touches the running copy
//! (Windows will not replace a running executable), and the holder is
//! restarted only when its build changes (the Mac's rule), which ends the
//! terminals once. The app does not do that restart: it points the task at
//! the new copy and leaves the old holder running; the runner restarts it
//! once the machine is idle (runner holder_update, `TMUXEDO_HOLDER_RESTART=task`).
//!
//! The task is the same definition `tmuxedo-runner install-service` writes
//! (`service::logon_task_xml`): at this user's logon, their own token, no
//! stored password, no elevation, `supervise -- holder --wait`.
//!
//! In separate-user mode the helper starts the account's holder, and the
//! owner's task is ended and removed (the Mac's `stopAndUnregister`).

use crate::launch::quote_arg;
use std::path::{Path, PathBuf};

pub const HOLDER_TASK: &str = r"\tmuxedo\holder";
pub const RUNNER_EXE: &str = "tmuxedo-runner.exe";

/// A `holderBuild` as a folder name.
pub fn valid_build(b: &str) -> bool {
    (1..=64).contains(&b.len())
        && b.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        && !b.starts_with('.')
}

/// Where the holder's copy of the runner lives for `build`.
pub fn holder_dir(local_app_data: &Path) -> PathBuf {
    local_app_data.join("tmuxedo").join("holder")
}

pub fn holder_exe(local_app_data: &Path, build: &str) -> Option<PathBuf> {
    valid_build(build).then(|| holder_dir(local_app_data).join(build).join(RUNNER_EXE))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The task definition (Task Scheduler schema 1.2), as the runner's
/// `service::logon_task_xml` writes it for the holder.
pub fn task_xml(user_sid: &str, exe: &Path) -> String {
    let mut args = String::new();
    for (i, a) in ["supervise", "--", "holder", "--wait"].iter().enumerate() {
        if i > 0 {
            args.push(' ');
        }
        quote_arg(a, &mut args);
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>tmuxedo terminal holder (keeps terminal sessions alive across runner restarts)</Description>
    <URI>{uri}</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{sid}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{sid}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>999</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>{args}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        uri = xml_escape(HOLDER_TASK),
        sid = xml_escape(user_sid),
        exe = xml_escape(&exe.display().to_string()),
        args = xml_escape(&args),
    )
}

/// The file `schtasks /XML` reads: UTF-16 little-endian with a byte-order mark.
pub fn utf16_file(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for u in text.encode_utf16() {
        out.extend(u.to_le_bytes());
    }
    out
}

/// What `schtasks` printed: UTF-16LE when it says so, else UTF-8.
pub fn decode_output(bytes: &[u8]) -> String {
    let utf16 = bytes.starts_with(&[0xFF, 0xFE])
        || (bytes.len() >= 4 && bytes.len() % 2 == 0 && bytes.iter().skip(1).step_by(2).take(16).all(|b| *b == 0));
    if utf16 {
        let body = bytes.strip_prefix(&[0xFF, 0xFE][..]).unwrap_or(bytes);
        let units: Vec<u16> = body.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// The program a registered task starts (`<Command>` of `schtasks /Query /XML`).
pub fn task_command(xml: &str) -> Option<String> {
    let start = xml.find("<Command>")? + "<Command>".len();
    let end = start + xml[start..].find("</Command>")?;
    let raw = xml[start..end].trim().trim_matches('"');
    let text = raw
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    (!text.is_empty()).then_some(text)
}

/// The same file, as Windows compares names.
pub fn same_path(a: &str, b: &Path) -> bool {
    let norm = |s: &str| {
        let s = s.replace('/', "\\");
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_lowercase()
    };
    norm(a) == norm(&b.to_string_lossy())
}

/// One thing to do to get the holder running from `want`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Copy the bundled runner to the holder's folder.
    Copy,
    /// Register (or replace) the task for `want`.
    Register,
    /// End the task's running instance (its supervisor).
    EndTask,
    /// End the holder running from an older copy (its pid).
    EndHolder(u32),
    /// Start the task now.
    Run,
    /// An older build's holder (its pid) keeps the terminals: nothing to do
    /// now. The runner (`TMUXEDO_HOLDER_RESTART=task`) ends it and runs the
    /// task, now pointed at the new copy, once no agent or chat turn is
    /// running and nobody used the machine for a while.
    WaitIdle(u32),
}

/// What the app does at start (full-access mode) to have the holder of this
/// build running: `registered`, the task's current program; `running`, the
/// running holder's pid and program, if any.
pub fn plan(want: &Path, copy_present: bool, registered: Option<&str>, running: Option<(u32, &str)>) -> Vec<Step> {
    let mut steps = vec![];
    if !copy_present {
        steps.push(Step::Copy);
    }
    let task_ok = registered.is_some_and(|r| same_path(r, want));
    if !task_ok {
        steps.push(Step::Register);
    }
    match running {
        Some((_, exe)) if same_path(exe, want) => {}
        Some((pid, _)) => {
            // Another build holds the pipe. Ending it now would end every
            // terminal, an agent's turn included: it stays until the machine
            // is idle, when the runner restarts it into the new copy.
            steps.push(Step::WaitIdle(pid));
        }
        None => steps.push(Step::Run),
    }
    steps
}

/// Holder folders that may go: every build but `keep` (a running one cannot
/// be deleted; that failure is ignored).
pub fn stale_builds(listing: &[String], keep: &str) -> Vec<String> {
    listing
        .iter()
        .filter(|b| valid_build(b) && !b.eq_ignore_ascii_case(keep))
        .cloned()
        .collect()
}

/// `schtasks` argument lists.
pub fn create_args(xml_file: &Path) -> Vec<String> {
    vec![
        "/Create".into(),
        "/TN".into(),
        HOLDER_TASK.into(),
        "/XML".into(),
        xml_file.display().to_string(),
        "/F".into(),
    ]
}

pub fn simple_args(verb: &str) -> Vec<String> {
    let mut v = vec![format!("/{verb}"), "/TN".into(), HOLDER_TASK.into()];
    if verb == "Delete" {
        v.push("/F".into());
    }
    if verb == "Query" {
        v.push("/XML".into());
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "S-1-5-21-1-2-3-1001";

    #[test]
    fn the_holder_copy_lives_per_build() {
        let base = Path::new(r"C:\Users\a\AppData\Local");
        assert_eq!(
            holder_exe(base, "0.9.1-ab12cd").unwrap(),
            base.join("tmuxedo")
                .join("holder")
                .join("0.9.1-ab12cd")
                .join(RUNNER_EXE)
        );
        for bad in ["", "..", "../x", r"a\b", "a b", ".hidden", &"x".repeat(65)] {
            assert!(holder_exe(base, bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn the_task_starts_the_holder_under_its_supervisor() {
        let exe = Path::new(r"C:\Users\a & b\AppData\Local\tmuxedo\holder\1\tmuxedo-runner.exe");
        let x = task_xml(SID, exe);
        assert!(x.contains(r"<URI>\tmuxedo\holder</URI>"));
        assert!(x.contains("<Arguments>supervise -- holder --wait</Arguments>"));
        assert!(x.contains(&format!("<UserId>{SID}</UserId>")));
        assert!(x.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(x.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(x.contains(r"<Command>C:\Users\a &amp; b\AppData"), "{x}");
        assert_eq!(task_command(&x).as_deref(), Some(&*exe.to_string_lossy()));
        let f = utf16_file(&x);
        assert_eq!(&f[..2], &[0xFF, 0xFE]);
        assert_eq!(decode_output(&f), x);
        assert_eq!(decode_output(b"plain"), "plain");
    }

    #[test]
    fn plans() {
        let want = Path::new(r"C:\L\tmuxedo\holder\2\tmuxedo-runner.exe");
        let w = want.to_str().unwrap();
        let old = r"C:\L\tmuxedo\holder\1\tmuxedo-runner.exe";
        // First start: copy, register, run.
        assert_eq!(plan(want, false, None, None), [Step::Copy, Step::Register, Step::Run]);
        // Everything in place.
        assert!(plan(want, true, Some(&w.to_uppercase()), Some((40, w))).is_empty());
        assert!(plan(want, true, Some(&format!(r"\\?\{w}")), Some((40, w))).is_empty());
        // Holder stopped (logged off and on again without the task, say).
        assert_eq!(plan(want, true, Some(w), None), [Step::Run]);
        // A new holder build: the task moves to the new copy, and the old
        // holder keeps the terminals until the runner finds the machine idle.
        assert_eq!(
            plan(want, false, Some(old), Some((40, old))),
            [Step::Copy, Step::Register, Step::WaitIdle(40)]
        );
        // The task points at the new copy but an old holder still runs.
        assert_eq!(plan(want, true, Some(w), Some((41, old))), [Step::WaitIdle(41)]);
    }

    #[test]
    fn an_app_start_never_ends_a_running_holder_of_another_build() {
        // proof:tmuxedo-runner-releases/holder-idle-restart-apps
        // An agent may be mid-turn in it: only the runner restarts it, when idle.
        let want = Path::new(r"C:\L\tmuxedo\holder\2\tmuxedo-runner.exe");
        let old = r"C:\L\tmuxedo\holder\1\tmuxedo-runner.exe";
        for (copy, reg) in [
            (false, None),
            (false, Some(old)),
            (true, Some(old)),
            (true, want.to_str()),
        ] {
            let steps = plan(want, copy, reg, Some((40, old)));
            assert!(
                !steps
                    .iter()
                    .any(|s| matches!(s, Step::EndTask | Step::EndHolder(_) | Step::Run)),
                "{steps:?}"
            );
            assert_eq!(steps.last(), Some(&Step::WaitIdle(40)));
            assert!(steps.contains(&Step::Register) == !reg.is_some_and(|r| same_path(r, want)));
        }
    }

    #[test]
    fn stale_folders_and_commands() {
        let l = vec!["1".to_string(), "2".into(), "..".into(), "TWO".into()];
        assert_eq!(stale_builds(&l, "two"), ["1", "2"]);
        assert_eq!(
            create_args(Path::new(r"C:\t\holder.xml")),
            ["/Create", "/TN", r"\tmuxedo\holder", "/XML", r"C:\t\holder.xml", "/F"]
        );
        assert_eq!(simple_args("Run"), ["/Run", "/TN", r"\tmuxedo\holder"]);
        assert_eq!(simple_args("Delete"), ["/Delete", "/TN", r"\tmuxedo\holder", "/F"]);
        assert_eq!(simple_args("Query"), ["/Query", "/TN", r"\tmuxedo\holder", "/XML"]);
    }
}
