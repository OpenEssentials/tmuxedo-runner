//! `install-service` / `uninstall-service`: two user services, the holder and
//! the runner, so restarting or upgrading the runner never touches the
//! holder (decision 0001). systemd --user on Linux, LaunchAgents on macOS,
//! per-user logon tasks on Windows (docs/design/windows.md §5).
//!
//! **Moving from the pre-rename services** (`aimux-holder.service` /
//! `aimux-runner.service`, LaunchAgents `ai.aimux.*`) without ending a session:
//! the old runner is stopped and removed (the runner holds no sessions); the
//! old holder is disabled and its unit file removed but it is NOT stopped, so
//! it keeps every PTY until it exits on its own (logout without lingering,
//! reboot, or `systemctl --user stop aimux-holder.service`). Meanwhile the new
//! holder runs `holder --wait` and stands by, and the new runner attaches to
//! the old holder (daemon::connect_holder). When the old holder is gone the
//! new one binds and the runner (restarted by its service) moves over.

use std::path::{Path, PathBuf};
use std::process::Command;

pub const HOLDER_UNIT: &str = "tmuxedo-holder.service";
pub const RUNNER_UNIT: &str = "tmuxedo-runner.service";
pub const HOLDER_LABEL: &str = "dev.tmuxedo.holder";
pub const RUNNER_LABEL: &str = "dev.tmuxedo.runner";
pub const LEGACY_HOLDER_UNIT: &str = "aimux-holder.service";
pub const LEGACY_RUNNER_UNIT: &str = "aimux-runner.service";
pub const LEGACY_HOLDER_LABEL: &str = "ai.aimux.holder";
pub const LEGACY_RUNNER_LABEL: &str = "ai.aimux.runner";

/// systemd's `Environment=` value for PATH: quoted, `%` doubled (a specifier otherwise).
fn unit_path(path: &str) -> String {
    format!("\"PATH={}\"", path.replace('%', "%%"))
}

/// `path`: crate::agent_path::service_path, so the agent CLIs are found.
pub fn holder_unit(exe: &Path, path: &str) -> String {
    format!(
        "[Unit]
Description=tmuxedo PTY holder (keeps terminal sessions alive across runner restarts)
Documentation=https://tmuxedo.dev

[Service]
Type=simple
# The login shell's PATH and the usual install folders (install-service writes it).
Environment={path}
# --wait: while an older holder still serves sessions, stand by until it exits.
ExecStart={exe} holder --wait
Restart=always
RestartSec=2
# Stopping the holder ends every session in it; that is what stopping it means.
KillMode=control-group

[Install]
WantedBy=default.target
",
        exe = exe.display(),
        path = unit_path(path)
    )
}

pub fn runner_unit(exe: &Path, path: &str) -> String {
    format!(
        "[Unit]
Description=tmuxedo runner (connects this machine to tmuxedo)
Documentation=https://tmuxedo.dev
Requires={HOLDER_UNIT}
After={HOLDER_UNIT} network-online.target
Wants=network-online.target

[Service]
Type=simple
# The login shell's PATH and the usual install folders, so agent CLIs are found.
Environment={path}
ExecStart={exe} run --no-start-holder
Restart=always
RestartSec=2
# 78: token revoked or replaced by another runner; do not loop.
RestartPreventExitStatus={code}

[Install]
WantedBy=default.target
",
        exe = exe.display(),
        code = crate::EXIT_NO_RESTART,
        path = unit_path(path)
    )
}

pub fn launch_agent(label: &str, exe: &Path, args: &[&str], log: &Path, path: &str) -> String {
    let args_xml: String = std::iter::once(exe.display().to_string())
        .chain(args.iter().map(|s| s.to_string()))
        .map(|a| format!("    <string>{}</string>\n", xml_escape(&a)))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{args_xml}  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>{path}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
        log = xml_escape(&log.display().to_string()),
        path = xml_escape(path)
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Windows logon tasks (docs/design/windows.md §5), in their own Task
/// Scheduler folder.
pub const HOLDER_TASK: &str = "\\tmuxedo\\holder";
pub const RUNNER_TASK: &str = "\\tmuxedo\\runner";

/// How long the Windows supervisor waits before starting its child again
/// (the systemd units' `RestartSec=2`).
pub const SUPERVISE_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// One argument for a Task Scheduler `<Arguments>` string, which the
/// program's C runtime splits by the usual Windows rules.
fn task_arg(a: &str, out: &mut String) {
    tmuxedo_holder::platform::spawn::quote_arg(a, out);
}

/// The task definition (Task Scheduler schema 1.2) for one logon task: start
/// at this user's logon, only while they are logged on (their own token, no
/// stored password, no elevation), one instance, no time limit, normal
/// priority, on battery too. The action is `exe supervise -- <args>`: Task
/// Scheduler's own restart-on-failure waits at least a minute and is not
/// documented to fire on a non-zero exit, so the supervisor restarts the
/// program every 2 s itself (as `Restart=always`), and the task's restart
/// setting only covers the supervisor.
pub fn logon_task_xml(user_sid: &str, exe: &Path, args: &[&str], description: &str) -> String {
    let mut a = String::new();
    for (i, arg) in ["supervise", "--"].iter().chain(args).enumerate() {
        if i > 0 {
            a.push(' ');
        }
        task_arg(arg, &mut a);
    }
    let sid = xml_escape(user_sid);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>{description}</Description>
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
        description = xml_escape(description),
        uri = xml_escape(if args.first() == Some(&"holder") {
            HOLDER_TASK
        } else {
            RUNNER_TASK
        }),
        exe = xml_escape(&exe.display().to_string()),
        args = xml_escape(&a),
    )
}

/// The file `schtasks /XML` reads: UTF-16 little-endian with a byte-order
/// mark, as the declaration says.
pub fn utf16_file(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for u in text.encode_utf16() {
        out.extend(u.to_le_bytes());
    }
    out
}

/// Windows: register (or replace) the two logon tasks with `schtasks.exe`
/// and start them now. `tmp` holds the task files for the moment
/// `schtasks` reads them.
pub fn schtasks_install_plan(tmp: &Path, exe: &Path, user_sid: &str) -> Vec<Step> {
    schtasks_register_plan(tmp, exe, user_sid, true)
}

/// As [`schtasks_install_plan`]; `start` false only registers (the tasks
/// already run: a runner that found itself at a new path, [`follow_binary`]).
pub fn schtasks_register_plan(tmp: &Path, exe: &Path, user_sid: &str, start: bool) -> Vec<Step> {
    let mut s = vec![];
    for (task, args, what) in [
        (
            HOLDER_TASK,
            vec!["holder", "--wait"],
            "tmuxedo terminal holder (keeps terminal sessions alive across runner restarts)",
        ),
        (
            RUNNER_TASK,
            vec!["run", "--no-start-holder"],
            "tmuxedo runner (connects this machine to tmuxedo)",
        ),
    ] {
        let file = tmp.join(format!("{}.xml", task.rsplit('\\').next().unwrap_or("task")));
        let f = file.to_string_lossy().into_owned();
        s.push(Step::WriteBytes(
            file.clone(),
            utf16_file(&logon_task_xml(user_sid, exe, &args, what)),
        ));
        s.push(Step::Run(cmd(&["schtasks", "/Create", "/TN", task, "/XML", &f, "/F"])));
        s.push(Step::Remove(file));
        if start {
            s.push(Step::Try(cmd(&["schtasks", "/Run", "/TN", task])));
            s.push(Step::Say(format!("installed the logon task {task}")));
        } else {
            s.push(Step::Say(format!("the logon task {task} now starts {}", exe.display())));
        }
    }
    s
}

/// The program a registered task starts: `<Command>` of the XML that
/// `schtasks /Query /XML` prints (entities undone). None when there is none.
pub fn task_command(xml: &str) -> Option<String> {
    let start = xml.find("<Command>")? + "<Command>".len();
    let end = start + xml[start..].find("</Command>")?;
    let raw = xml[start..end].trim();
    let raw = raw.trim_matches('"');
    let text = raw
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    (!text.is_empty()).then_some(text)
}

/// Whether a task that starts `registered` must be registered again for
/// `exe`: it names another file (Windows compares names without case). No
/// task (not installed, or unreadable) changes nothing.
pub fn tasks_need_update(registered: Option<&str>, exe: &Path) -> bool {
    let norm = |s: &str| {
        let s = s.replace('/', "\\");
        s.strip_prefix("\\\\?\\").unwrap_or(&s).to_lowercase()
    };
    registered.is_some_and(|r| norm(r) != norm(&exe.to_string_lossy()))
}

/// Text that `schtasks` printed: UTF-16 little-endian when it says so
/// (a byte-order mark, or a NUL in every second byte), else UTF-8 or the
/// console's code page read as UTF-8 (the XML is ASCII but for paths).
pub fn decode_output(bytes: &[u8]) -> String {
    let utf16 = bytes.starts_with(&[0xFF, 0xFE])
        || (bytes.len() >= 4 && bytes.len() & 1 == 0 && bytes.iter().skip(1).step_by(2).take(16).all(|b| *b == 0));
    if utf16 {
        let body = bytes.strip_prefix(&[0xFF, 0xFE][..]).unwrap_or(bytes);
        let units: Vec<u16> = body.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Windows: when the logon tasks start another binary than this one (an
/// update or the installer put a new version in a new `app-<version>`
/// folder, windows.md §5, §12.2), register both again for this path. The
/// running tasks are not restarted: the next start (logon, the supervisor's
/// restart) runs this binary. Nothing when the tasks are not installed.
#[cfg(windows)]
pub fn follow_binary() -> Result<bool, String> {
    let exe = crate::update::current_exe()?;
    let out = Command::new("schtasks")
        .args(["/Query", "/TN", RUNNER_TASK, "/XML"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("schtasks: {e}"))?;
    if !out.status.success() {
        return Ok(false);
    }
    let registered = task_command(&decode_output(&out.stdout));
    if !tasks_need_update(registered.as_deref(), &exe) {
        return Ok(false);
    }
    let sid = tmuxedo_holder::platform::current_user_sid().map_err(|e| format!("reading your user SID: {e}"))?;
    let tmp = crate::paths::state_dir();
    std::fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    execute(schtasks_register_plan(&tmp, &exe, sid.as_str(), false))?;
    Ok(true)
}

/// Windows: end and delete both tasks. Ending a task ends the processes it
/// started, so this stops the holder and every session in it, as stopping
/// the services does elsewhere.
pub fn schtasks_uninstall_plan() -> Vec<Step> {
    let mut s = vec![];
    for task in [RUNNER_TASK, HOLDER_TASK] {
        s.push(Step::Try(cmd(&["schtasks", "/End", "/TN", task])));
        s.push(Step::Try(cmd(&["schtasks", "/Delete", "/TN", task, "/F"])));
    }
    s.push(Step::Say(format!("removed {RUNNER_TASK} and {HOLDER_TASK}")));
    s
}

/// What the supervisor does after its child exits with `code` (`None`: no
/// code, e.g. it could not be started or was ended): start it again after
/// [`SUPERVISE_DELAY`], unless the runner said not to (token revoked or
/// replaced; `RestartPreventExitStatus` in the systemd unit).
pub fn supervise_again(code: Option<i32>) -> bool {
    code != Some(crate::EXIT_NO_RESTART)
}

/// `tmuxedo-runner supervise -- <args>`: the action of a Windows logon task
/// (see [`logon_task_xml`]). Runs this binary with `args` and starts it again
/// whenever it exits. Its own console is let go of first, and the child gets
/// none that shows (`CREATE_NO_WINDOW`), so a logon task opens no window
/// (beyond a moment's flash at logon). Not used on Unix.
pub fn supervise(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("supervise: nothing to run");
        return 2;
    }
    let exe = match crate::update::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("supervise: {e}");
            return 1;
        }
    };
    #[cfg(windows)]
    {
        // SAFETY: plain call; the supervisor needs no console of its own.
        unsafe { windows_sys::Win32::System::Console::FreeConsole() };
    }
    loop {
        let mut c = Command::new(&exe);
        c.args(args);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        let code = match c.status() {
            Ok(st) => st.code(),
            Err(e) => {
                crate::log!("supervise: {}: {e}", exe.display());
                None
            }
        };
        if !supervise_again(code) {
            return code.unwrap_or(0);
        }
        std::thread::sleep(SUPERVISE_DELAY);
    }
}

fn systemd_dir() -> PathBuf {
    crate::paths::config_home().join("systemd/user")
}

fn launch_agents_dir() -> PathBuf {
    tmuxedo_holder::home_dir().join("Library/LaunchAgents")
}

/// One thing [`install`] / [`uninstall`] does, in order. A plan is built
/// first (pure, unit-tested) and then executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Write(PathBuf, String),
    WriteBytes(PathBuf, Vec<u8>),
    Remove(PathBuf),
    /// A command whose failure aborts the install.
    Run(Vec<String>),
    /// A command whose failure is ignored (e.g. stopping what is not running).
    Try(Vec<String>),
    Say(String),
}

fn cmd(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// systemd --user: install (or refresh) the tmuxedo units and retire the
/// pre-rename ones without stopping the old holder.
pub fn systemd_install_plan(dir: &Path, exe: &Path, path: &str, legacy_runner: bool, legacy_holder: bool) -> Vec<Step> {
    let mut s = vec![
        Step::Write(dir.join(HOLDER_UNIT), holder_unit(exe, path)),
        Step::Write(dir.join(RUNNER_UNIT), runner_unit(exe, path)),
        Step::Say(format!("wrote {HOLDER_UNIT} and {RUNNER_UNIT} in {}", dir.display())),
        Step::Say(format!("service PATH: {path}")),
    ];
    if legacy_runner {
        // The runner holds no sessions: stopping it is free.
        s.push(Step::Try(cmd(&[
            "systemctl",
            "--user",
            "disable",
            "--now",
            LEGACY_RUNNER_UNIT,
        ])));
        s.push(Step::Remove(dir.join(LEGACY_RUNNER_UNIT)));
    }
    if legacy_holder {
        // Disabled and its file removed, but left running: it keeps every
        // session until it exits; tmuxedo-holder (--wait) takes over then.
        s.push(Step::Try(cmd(&["systemctl", "--user", "disable", LEGACY_HOLDER_UNIT])));
        s.push(Step::Remove(dir.join(LEGACY_HOLDER_UNIT)));
    }
    s.push(Step::Run(cmd(&["systemctl", "--user", "daemon-reload"])));
    s.push(Step::Run(cmd(&[
        "systemctl",
        "--user",
        "enable",
        "--now",
        HOLDER_UNIT,
        RUNNER_UNIT,
    ])));
    if legacy_holder {
        s.push(Step::Say(format!(
            "moved from the aimux services. The old holder ({LEGACY_HOLDER_UNIT}) keeps your current terminal \
             sessions until it exits; the runner uses it meanwhile and {HOLDER_UNIT} takes over afterwards. \
             To switch now (ENDS those sessions; agents come back with `claude --resume`): \
             systemctl --user stop {LEGACY_HOLDER_UNIT}"
        )));
    }
    s
}

/// LaunchAgents: same idea; the old holder job stays loaded until it exits
/// or the user logs out, its plist is removed so it never loads again.
pub fn launchd_install_plan(
    agents: &Path,
    logs: &Path,
    uid: u32,
    exe: &Path,
    path: &str,
    legacy_runner: bool,
    legacy_holder: bool,
) -> Vec<Step> {
    let target = format!("gui/{uid}");
    let mut s = vec![Step::Say(format!("service PATH: {path}"))];
    if legacy_runner {
        let p = agents.join(format!("{LEGACY_RUNNER_LABEL}.plist"));
        s.push(Step::Try(cmd(&["launchctl", "bootout", &target, &p.to_string_lossy()])));
        s.push(Step::Remove(p));
    }
    if legacy_holder {
        s.push(Step::Remove(agents.join(format!("{LEGACY_HOLDER_LABEL}.plist"))));
    }
    for (label, args, log) in [
        (HOLDER_LABEL, vec!["holder", "--wait"], logs.join("tmuxedo-holder.log")),
        (RUNNER_LABEL, vec!["run"], logs.join("tmuxedo-runner.log")),
    ] {
        let plist = agents.join(format!("{label}.plist"));
        let p = plist.to_string_lossy().into_owned();
        s.push(Step::Write(plist.clone(), launch_agent(label, exe, &args, &log, path)));
        s.push(Step::Try(cmd(&["launchctl", "bootout", &target, &p])));
        s.push(Step::Run(cmd(&["launchctl", "bootstrap", &target, &p])));
        s.push(Step::Say(format!("installed {p}")));
    }
    if legacy_holder {
        s.push(Step::Say(format!(
            "moved from the aimux LaunchAgents. The old holder ({LEGACY_HOLDER_LABEL}) keeps your current terminal \
             sessions until it exits (at the latest when you log out); {HOLDER_LABEL} takes over afterwards. \
             To switch now (ENDS those sessions): launchctl bootout {target}/{LEGACY_HOLDER_LABEL}"
        )));
    }
    s
}

fn execute(steps: Vec<Step>) -> Result<(), String> {
    for step in steps {
        match step {
            Step::Write(p, body) => std::fs::write(&p, body).map_err(|e| format!("{}: {e}", p.display()))?,
            Step::WriteBytes(p, body) => std::fs::write(&p, body).map_err(|e| format!("{}: {e}", p.display()))?,
            Step::Remove(p) => {
                let _ = std::fs::remove_file(&p);
            }
            Step::Run(a) => {
                let r = run(&a[0], &a[1..].iter().map(String::as_str).collect::<Vec<_>>());
                // launchctl bootstrap fails on older macOS: fall back to load -w.
                if r.is_err() && a[0] == "launchctl" && a.get(1).is_some_and(|x| x == "bootstrap") {
                    run("launchctl", &["load", "-w", &a[3]])?;
                } else {
                    r?;
                }
            }
            Step::Try(a) => {
                let _ = run(&a[0], &a[1..].iter().map(String::as_str).collect::<Vec<_>>());
            }
            Step::Say(m) => eprintln!("{m}"),
        }
    }
    Ok(())
}

fn run(cmd: &str, args: &[&str]) -> Result<(), String> {
    let st = Command::new(cmd)
        .args(args)
        .status()
        .map_err(|e| format!("{cmd}: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("{cmd} {} failed ({st})", args.join(" ")))
    }
}

/// Windows: the logon tasks, named by the current user's SID (no user name
/// to escape, and it survives a rename). Their files go through the state
/// folder for the moment `schtasks` reads them.
#[cfg(windows)]
fn install_tasks(exe: &Path) -> Result<(), String> {
    let sid = tmuxedo_holder::platform::current_user_sid().map_err(|e| format!("reading your user SID: {e}"))?;
    let tmp = crate::paths::state_dir();
    std::fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    execute(schtasks_install_plan(&tmp, exe, sid.as_str()))
}

#[cfg(not(windows))]
fn install_tasks(_exe: &Path) -> Result<(), String> {
    Err("logon tasks are for Windows".into())
}

pub fn install() -> Result<(), String> {
    let exe = crate::update::current_exe()?;
    if let Some(dir) = exe.parent() {
        // `tmuxedo` (CLI) and the deprecated aliases beside the binary.
        if exe.file_name().and_then(|n| n.to_str()) == Some(crate::migrate::BIN) {
            if let Err(e) = crate::migrate::ensure_aliases(dir) {
                eprintln!("note: {e}");
            }
        }
    }
    if cfg!(windows) {
        return install_tasks(&exe);
    }
    // Services start with a bare PATH; agent CLIs live in the user's folders.
    let path = crate::agent_path::for_service();
    if cfg!(target_os = "macos") {
        let agents = launch_agents_dir();
        std::fs::create_dir_all(&agents).map_err(|e| e.to_string())?;
        let logs = tmuxedo_holder::home_dir().join("Library/Logs");
        let _ = std::fs::create_dir_all(&logs);
        let uid = crate::platform::uid();
        let lr = agents.join(format!("{LEGACY_RUNNER_LABEL}.plist")).exists();
        let lh = agents.join(format!("{LEGACY_HOLDER_LABEL}.plist")).exists();
        return execute(launchd_install_plan(&agents, &logs, uid, &exe, &path, lr, lh));
    }
    let dir = systemd_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let lr = dir.join(LEGACY_RUNNER_UNIT).exists();
    let lh = dir.join(LEGACY_HOLDER_UNIT).exists();
    execute(systemd_install_plan(&dir, &exe, &path, lr, lh))?;
    linger_hint();
    Ok(())
}

/// The transient unit [`move_units_on_start`] runs `install-service` in.
pub const UNIT_MOVE_UNIT: &str = "tmuxedo-unit-move";

/// The one decision for moving the services at start: a runner that systemd
/// started from the aimux-era unit (`cgroup` is `/proc/self/cgroup`) whose
/// unit file is still installed returns the command that moves them over,
/// else None. The command runs [`install`] in its own transient unit, because
/// install stops `aimux-runner.service` and with it every process in its
/// cgroup, this one included; the old holder keeps running (see the module
/// docs), so no session ends. Without `--collect` a failed move stays as a
/// failed unit and the next start's `systemd-run` is refused, so a move that
/// fails is tried once, not on every restart.
pub fn unit_move_command(cgroup: &str, legacy_runner_file: bool, exe: &Path) -> Option<Vec<String>> {
    let in_legacy = cgroup.lines().any(|l| l.split('/').any(|c| c == LEGACY_RUNNER_UNIT));
    (in_legacy && legacy_runner_file).then(|| {
        vec![
            "systemd-run".into(),
            "--user".into(),
            "--quiet".into(),
            format!("--unit={UNIT_MOVE_UNIT}"),
            "--description=tmuxedo: move the aimux-era services to tmuxedo-holder/tmuxedo-runner".into(),
            exe.to_string_lossy().into_owned(),
            "install-service".into(),
        ]
    })
}

/// At `run` start on Linux: move the services when [`unit_move_command`] says
/// so. Returns a log line when it did something. macOS and Windows: the user
/// runs `install-service` (a LaunchAgent bootout takes its whole job down).
pub fn move_units_on_start() -> Option<String> {
    if !cfg!(target_os = "linux") || tmuxedo_holder::env_os("NO_MIGRATE").is_some() {
        return None;
    }
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let exe = crate::update::current_exe().ok()?;
    let argv = unit_move_command(&cgroup, systemd_dir().join(LEGACY_RUNNER_UNIT).exists(), &exe)?;
    Some(
        match run(&argv[0], &argv[1..].iter().map(String::as_str).collect::<Vec<_>>()) {
            Ok(()) => format!(
                "started under {LEGACY_RUNNER_UNIT}: moving to {HOLDER_UNIT}/{RUNNER_UNIT} \
             (systemctl --user status {UNIT_MOVE_UNIT}); this runner stops and {RUNNER_UNIT} takes over, \
             sessions stay with the old holder until it exits"
            ),
            Err(e) => format!(
                "started under {LEGACY_RUNNER_UNIT}, could not move the services ({e}); \
             run `tmuxedo-runner install-service` (systemctl --user reset-failed {UNIT_MOVE_UNIT} to retry)"
            ),
        },
    )
}

fn linger_hint() {
    let user = std::env::var("USER").unwrap_or_default();
    let out = Command::new("loginctl")
        .args(["show-user", &user, "-p", "Linger"])
        .output();
    let lingering = matches!(&out, Ok(o) if String::from_utf8_lossy(&o.stdout).contains("Linger=yes"));
    if !lingering {
        eprintln!();
        eprintln!("  Note: without lingering, your user services stop when you log out.");
        eprintln!("  To keep sessions running: sudo loginctl enable-linger {user}");
    }
}

/// Stop and remove the services, the tmuxedo ones and any pre-rename ones.
pub fn uninstall() -> Result<(), String> {
    if cfg!(windows) {
        return execute(schtasks_uninstall_plan());
    }
    if cfg!(target_os = "macos") {
        let uid = crate::platform::uid();
        for label in [RUNNER_LABEL, HOLDER_LABEL, LEGACY_RUNNER_LABEL, LEGACY_HOLDER_LABEL] {
            let path = launch_agents_dir().join(format!("{label}.plist"));
            let _ = run(
                "launchctl",
                &["bootout", &format!("gui/{uid}"), &path.to_string_lossy()],
            );
            let _ = std::fs::remove_file(&path);
        }
        return Ok(());
    }
    let units = [RUNNER_UNIT, HOLDER_UNIT, LEGACY_RUNNER_UNIT, LEGACY_HOLDER_UNIT];
    let mut args = vec!["--user", "disable", "--now"];
    args.extend(units);
    let _ = run("systemctl", &args);
    for u in units {
        let _ = std::fs::remove_file(systemd_dir().join(u));
    }
    let _ = run("systemctl", &["--user", "daemon-reload"]);
    eprintln!("removed {RUNNER_UNIT} and {HOLDER_UNIT}");
    Ok(())
}

/// Whether a service installed by `tmuxedo-runner install` keeps the holder
/// (so a restart brings it back from the installed binary, and the runner
/// with it): the systemd user unit or the launch agent. Windows' holder task
/// runs a per-build copy that the app replaces (windows/core holdertask), so
/// it is left to the app.
pub fn holder_restartable() -> bool {
    if cfg!(windows) {
        return false;
    }
    if cfg!(target_os = "macos") {
        return launch_agents_dir().join(format!("{HOLDER_LABEL}.plist")).exists();
    }
    systemd_dir().join(HOLDER_UNIT).exists()
}

/// Restart the holder (ends every session). Used by `update --holder`. An
/// pre-rename holder that is still serving is stopped too, so the restarted
/// tmuxedo holder is the only one.
pub fn restart_holder(holder_pid: Option<u32>) -> Result<(), String> {
    if cfg!(windows) {
        // Ending the task ends the supervisor; the holder it started may
        // outlive it (whether Task Scheduler ends the tree is not
        // documented), so it is ended by pid too.
        let _ = run("schtasks", &["/End", "/TN", HOLDER_TASK]);
        if let Some(pid) = holder_pid {
            crate::platform::signal(pid as i32, crate::platform::sig::SIGTERM);
        }
        run("schtasks", &["/Run", "/TN", HOLDER_TASK])?;
        let _ = run("schtasks", &["/End", "/TN", RUNNER_TASK]);
        return run("schtasks", &["/Run", "/TN", RUNNER_TASK]);
    }
    if cfg!(target_os = "macos") {
        let uid = crate::platform::uid();
        let _ = run("launchctl", &["bootout", &format!("gui/{uid}/{LEGACY_HOLDER_LABEL}")]);
        return run("launchctl", &["kickstart", "-k", &format!("gui/{uid}/{HOLDER_LABEL}")]);
    }
    if systemd_dir().join(HOLDER_UNIT).exists() {
        let _ = run("systemctl", &["--user", "stop", LEGACY_HOLDER_UNIT]);
        return run("systemctl", &["--user", "restart", HOLDER_UNIT, RUNNER_UNIT]);
    }
    if systemd_dir().join(LEGACY_HOLDER_UNIT).exists() {
        return run(
            "systemctl",
            &["--user", "restart", LEGACY_HOLDER_UNIT, LEGACY_RUNNER_UNIT],
        );
    }
    match holder_pid {
        Some(pid) if crate::platform::signal(pid as i32, crate::platform::sig::SIGTERM) => Ok(()),
        _ => Err("no holder service and no running holder found".into()),
    }
}

/// End a holder an app keeps (holder_update::Restart::Signal): launchd's
/// KeepAlive starts it again from the app's current binary (or this runner's
/// next start does, for a profile copy). The runner loses its holder and
/// exits; the app starts the runner again.
pub fn end_app_holder(holder_pid: u32) -> Result<(), String> {
    if crate::platform::signal(holder_pid as i32, crate::platform::sig::SIGTERM) {
        Ok(())
    } else {
        Err(format!("could not end the holder (pid {holder_pid})"))
    }
}

/// Whether the holder task's program (`<Command>`) is this build's holder
/// copy, `…\holder\<build>\tmuxedo-runner.exe` (windows/core holdertask).
pub fn task_runs_build(command: &str, build: &str) -> bool {
    let c = command.trim().trim_matches('"').replace('/', "\\").to_lowercase();
    let want = format!("\\holder\\{}\\tmuxedo-runner.exe", build.to_lowercase());
    !build.is_empty() && c.ends_with(&want)
}

/// The Windows app's holder task (holder_update::Restart::Task): only once
/// the app has pointed it at this build's copy (else the task would start the
/// old build again), end the task and the holder, then run the task.
pub fn restart_holder_task(holder_pid: u32, build: &str) -> Result<(), String> {
    let out = Command::new("schtasks")
        .args(["/Query", "/TN", HOLDER_TASK, "/XML"])
        .output()
        .map_err(|e| format!("schtasks: {e}"))?;
    let xml = decode_output(&out.stdout);
    let cmd = task_command(&xml).ok_or_else(|| format!("no holder task {HOLDER_TASK}"))?;
    if !task_runs_build(&cmd, build) {
        return Err(format!(
            "the holder task still starts {cmd}, not build {build}; the app moves it at its next start"
        ));
    }
    let _ = run("schtasks", &["/End", "/TN", HOLDER_TASK]);
    crate::platform::signal(holder_pid as i32, crate::platform::sig::SIGTERM);
    run("schtasks", &["/Run", "/TN", HOLDER_TASK])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_holder_task_restarts_only_into_this_builds_copy() {
        // proof:tmuxedo-runner-releases/holder-idle-restart-apps
        let xml = "<Task><Actions><Exec><Command>C:\\Users\\a &amp; b\\AppData\\Local\\tmuxedo\\holder\\0.9.1-ab12\\tmuxedo-runner.exe</Command>\
                   <Arguments>supervise -- holder --wait</Arguments></Exec></Actions></Task>";
        let cmd = task_command(xml).unwrap();
        assert!(cmd.starts_with("C:\\Users\\a & b\\"), "{cmd}");
        assert!(task_runs_build(&cmd, "0.9.1-ab12"));
        assert!(task_runs_build(&format!("\"{}\"", cmd.to_uppercase()), "0.9.1-AB12"));
        // The app has not moved the task to the new copy yet: no restart.
        assert!(!task_runs_build(&cmd, "0.9.2-cd34"));
        assert!(!task_runs_build(&cmd, ""));
        assert!(!task_runs_build(
            "C:\\Program Files\\tmuxedo\\tmuxedo-runner.exe",
            "0.9.1-ab12"
        ));
    }

    #[test]
    fn units_reference_the_binary_and_each_other() {
        let exe = Path::new("/home/u/.local/bin/tmuxedo-runner");
        let path = "/home/u/.local/bin:/home/u/100%/bin:/usr/bin";
        let h = holder_unit(exe, path);
        assert!(
            h.contains("Environment=\"PATH=/home/u/.local/bin:/home/u/100%%/bin:/usr/bin\""),
            "{h}"
        );
        assert!(h.contains("ExecStart=/home/u/.local/bin/tmuxedo-runner holder --wait"));
        assert!(h.contains("Restart=always"));
        let r = runner_unit(exe, path);
        assert!(r.contains("Environment=\"PATH=/home/u/.local/bin:"), "{r}");
        assert!(r.contains("ExecStart=/home/u/.local/bin/tmuxedo-runner run --no-start-holder"));
        assert!(r.contains("Requires=tmuxedo-holder.service"));
        assert!(r.contains("After=tmuxedo-holder.service"));
        assert!(r.contains("Restart=always"));
        assert!(r.contains("RestartPreventExitStatus=78"));
        assert!(!h.contains("aimux") && !r.contains("aimux"));
        let p = launch_agent(
            RUNNER_LABEL,
            exe,
            &["run"],
            Path::new("/tmp/l.log"),
            "/a&b/bin:/usr/bin",
        );
        assert!(p.contains("<key>EnvironmentVariables</key>\n  <dict>\n    <key>PATH</key>\n    <string>/a&amp;b/bin:/usr/bin</string>"), "{p}");
        assert!(p.contains("<string>dev.tmuxedo.runner</string>"));
        assert!(p.contains("<string>/home/u/.local/bin/tmuxedo-runner</string>\n    <string>run</string>"));
        assert!(p.contains("<key>KeepAlive</key>"));
    }

    #[test]
    fn logon_tasks_supervise_the_holder_and_runner() {
        let exe = Path::new("C:\\Users\\a b\\AppData\\Local\\tmuxedo\\app-1.2.3\\tmuxedo-runner.exe");
        let sid = "S-1-5-21-1-2-3-1001";
        let x = logon_task_xml(sid, exe, &["holder", "--wait"], "holder & <co>");
        assert!(x.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>"));
        assert!(x.contains("<URI>\\tmuxedo\\holder</URI>"));
        assert!(x.contains("<Description>holder &amp; &lt;co&gt;</Description>"));
        assert_eq!(x.matches(&format!("<UserId>{sid}</UserId>")).count(), 2);
        assert!(x.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(x.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(x.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(x.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(x.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(x.contains(&format!("<Command>{}</Command>", exe.display())));
        assert!(x.contains("<Arguments>supervise -- holder --wait</Arguments>"));
        let r = logon_task_xml(sid, exe, &["run", "--no-start-holder"], "runner");
        assert!(r.contains("<URI>\\tmuxedo\\runner</URI>"));
        assert!(r.contains("<Arguments>supervise -- run --no-start-holder</Arguments>"));
        // Arguments are quoted for the C runtime, then escaped for XML.
        let q = logon_task_xml(sid, exe, &["run", "--work-dir", "C:\\my work\\", "a\"&b"], "r");
        assert!(
            q.contains("<Arguments>supervise -- run --work-dir \"C:\\my work\\\\\" \"a\\\"&amp;b\"</Arguments>"),
            "{q}"
        );
        assert!(!x.contains("aimux") && !x.contains("Password"));
    }

    #[test]
    fn task_files_are_utf16_with_a_bom() {
        assert_eq!(utf16_file("<é"), vec![0xFF, 0xFE, b'<', 0, 0xE9, 0]);
    }

    #[test]
    fn tasks_follow_the_binary_to_a_new_folder() {
        let exe = Path::new(r"C:\Users\u\AppData\Local\tmuxedo\app-1.2.0\tmuxedo-runner.exe");
        let xml = logon_task_xml(
            "S-1-5-21-9",
            Path::new(r"C:\Users\u\AppData\Local\tmuxedo\app-1.1.0\tmuxedo-runner.exe"),
            &["run"],
            "x",
        );
        let old = task_command(&xml).unwrap();
        assert!(old.ends_with(r"app-1.1.0\tmuxedo-runner.exe"), "{old}");
        assert!(tasks_need_update(Some(&old), exe));
        assert!(
            !tasks_need_update(Some(&old.to_uppercase()), Path::new(&old)),
            "case is not a difference"
        );
        assert!(!tasks_need_update(Some(r"\\?\C:\a\r.exe"), Path::new("c:/a/r.exe")));
        assert!(!tasks_need_update(None, exe), "not installed: nothing to do");
        assert_eq!(
            task_command("<Exec><Command>\"C:\\R&amp;D\\r.exe\"</Command></Exec>").as_deref(),
            Some(r"C:\R&D\r.exe")
        );
        assert_eq!(task_command("<Exec></Exec>"), None);
        // schtasks's output, as UTF-16 or as bytes.
        assert_eq!(
            decode_output(&utf16_file("<Command>a</Command>")),
            "<Command>a</Command>"
        );
        let bare: Vec<u8> = "<C>".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode_output(&bare), "<C>");
        assert_eq!(decode_output(b"<Command>b</Command>"), "<Command>b</Command>");
        // Registering again does not start a second copy.
        let plan = schtasks_register_plan(Path::new("/state"), exe, "S-1-5-21-9", false);
        assert!(!plan
            .iter()
            .any(|s| matches!(s, Step::Try(c) if c.contains(&"/Run".to_string()))));
        assert_eq!(plan.iter().filter(|s| matches!(s, Step::Run(_))).count(), 2);
    }

    #[test]
    fn schtasks_plans() {
        let exe = Path::new("C:\\t\\tmuxedo-runner.exe");
        let plan = schtasks_install_plan(Path::new("/state"), exe, "S-1-5-21-9");
        let r = runs(&plan);
        assert_eq!(
            r,
            vec![
                "schtasks /Create /TN \\tmuxedo\\holder /XML /state/holder.xml /F",
                "schtasks /Run /TN \\tmuxedo\\holder",
                "schtasks /Create /TN \\tmuxedo\\runner /XML /state/runner.xml /F",
                "schtasks /Run /TN \\tmuxedo\\runner",
            ]
        );
        // Each task file is written before it is read and removed after.
        let file = Path::new("/state/holder.xml");
        let w = plan
            .iter()
            .position(|s| matches!(s, Step::WriteBytes(p, _) if p == file))
            .unwrap();
        let rm = plan
            .iter()
            .position(|s| *s == Step::Remove(file.to_path_buf()))
            .unwrap();
        assert!(w < 1 && rm == 2);
        let Step::WriteBytes(_, b) = &plan[w] else {
            unreachable!()
        };
        assert_eq!(&b[..2], &[0xFF, 0xFE]);
        let u = runs(&schtasks_uninstall_plan());
        assert_eq!(
            u,
            vec![
                "schtasks /End /TN \\tmuxedo\\runner",
                "schtasks /Delete /TN \\tmuxedo\\runner /F",
                "schtasks /End /TN \\tmuxedo\\holder",
                "schtasks /Delete /TN \\tmuxedo\\holder /F",
            ]
        );
    }

    #[test]
    fn the_supervisor_stops_only_when_told_not_to_restart() {
        assert!(supervise_again(Some(0)));
        assert!(supervise_again(Some(1)));
        assert!(supervise_again(None));
        assert!(!supervise_again(Some(crate::EXIT_NO_RESTART)));
    }

    fn runs(plan: &[Step]) -> Vec<String> {
        plan.iter()
            .filter_map(|s| match s {
                Step::Run(a) | Step::Try(a) => Some(a.join(" ")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn fresh_systemd_install() {
        let d = Path::new("/h/.config/systemd/user");
        let plan = systemd_install_plan(d, Path::new("/b/tmuxedo-runner"), "/p:/usr/bin", false, false);
        assert!(plan.contains(&Step::Write(
            d.join(HOLDER_UNIT),
            holder_unit(Path::new("/b/tmuxedo-runner"), "/p:/usr/bin")
        )));
        assert_eq!(
            runs(&plan),
            vec![
                "systemctl --user daemon-reload",
                "systemctl --user enable --now tmuxedo-holder.service tmuxedo-runner.service"
            ]
        );
        assert!(!plan.iter().any(|s| matches!(s, Step::Remove(_))));
    }

    #[test]
    fn systemd_migration_never_stops_the_old_holder() {
        let d = Path::new("/h/.config/systemd/user");
        let plan = systemd_install_plan(d, Path::new("/b/tmuxedo-runner"), "/usr/bin", true, true);
        let r = runs(&plan);
        assert_eq!(
            r,
            vec![
                "systemctl --user disable --now aimux-runner.service",
                "systemctl --user disable aimux-holder.service",
                "systemctl --user daemon-reload",
                "systemctl --user enable --now tmuxedo-holder.service tmuxedo-runner.service"
            ]
        );
        // Nothing stops, restarts or kills the old holder.
        for c in &r {
            assert!(
                !(c.contains("aimux-holder") && (c.contains("--now") || c.contains(" stop") || c.contains("restart"))),
                "{c}"
            );
        }
        assert!(plan.contains(&Step::Remove(d.join(LEGACY_RUNNER_UNIT))));
        assert!(plan.contains(&Step::Remove(d.join(LEGACY_HOLDER_UNIT))));
        // The new units are written before anything old is touched.
        let first_old = plan.iter().position(|s| matches!(s, Step::Try(_))).unwrap();
        let last_write = plan.iter().rposition(|s| matches!(s, Step::Write(..))).unwrap();
        assert!(last_write < first_old);
        assert!(plan
            .iter()
            .any(|s| matches!(s, Step::Say(m) if m.contains("systemctl --user stop aimux-holder.service"))));
    }

    #[test]
    fn launchd_migration_keeps_the_old_holder_loaded() {
        let a = Path::new("/Users/u/Library/LaunchAgents");
        let plan = launchd_install_plan(
            a,
            Path::new("/Users/u/Library/Logs"),
            501,
            Path::new("/b/tmuxedo-runner"),
            "/Users/u/.local/bin:/usr/bin",
            true,
            true,
        );
        let r = runs(&plan);
        assert!(
            r.contains(&"launchctl bootout gui/501 /Users/u/Library/LaunchAgents/ai.aimux.runner.plist".to_string())
        );
        assert!(!r.iter().any(|c| c.contains("ai.aimux.holder")), "{r:?}");
        assert!(plan.contains(&Step::Remove(a.join("ai.aimux.holder.plist"))));
        assert!(r.contains(
            &"launchctl bootstrap gui/501 /Users/u/Library/LaunchAgents/dev.tmuxedo.holder.plist".to_string()
        ));
        assert!(r.contains(
            &"launchctl bootstrap gui/501 /Users/u/Library/LaunchAgents/dev.tmuxedo.runner.plist".to_string()
        ));
        let holder_plist = plan
            .iter()
            .find_map(|s| match s {
                Step::Write(p, b) if p.ends_with("dev.tmuxedo.holder.plist") => Some(b.clone()),
                _ => None,
            })
            .unwrap();
        assert!(holder_plist.contains("<string>holder</string>\n    <string>--wait</string>"));
        assert!(holder_plist.contains("tmuxedo-holder.log"));
        assert!(holder_plist.contains("<string>/Users/u/.local/bin:/usr/bin</string>"));
    }

    #[test]
    fn only_a_runner_in_the_aimux_era_unit_moves_the_services_proof_aimux_scrub_runner() {
        // proof:aimux-scrub/runner
        let exe = Path::new("/home/u/.local/bin/tmuxedo-runner");
        let legacy = "0::/user.slice/user-1000.slice/app.slice/aimux-runner.service\n";
        let cmd = unit_move_command(legacy, true, exe).expect("moves");
        assert_eq!(
            &cmd[..4],
            ["systemd-run", "--user", "--quiet", "--unit=tmuxedo-unit-move"]
        );
        assert_eq!(
            &cmd[cmd.len() - 2..],
            ["/home/u/.local/bin/tmuxedo-runner", "install-service"]
        );
        // Its unit file is gone already (moved by hand): nothing to rewrite.
        assert_eq!(unit_move_command(legacy, false, exe), None);
        // Started by tmuxedo-runner.service, from a terminal, or by the old holder's unit.
        for cg in [
            "0::/user.slice/user-1000.slice/app.slice/tmuxedo-runner.service\n",
            "0::/user.slice/user-1000.slice/session-3.scope\n",
            "0::/user.slice/user-1000.slice/aimux-holder.service\n",
            "0::/x/aimux-runner.service.d\n",
        ] {
            assert_eq!(unit_move_command(cg, true, exe), None, "{cg}");
        }
    }
}
