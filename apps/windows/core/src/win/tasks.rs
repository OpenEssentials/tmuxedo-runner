//! The holder's logon task through `schtasks.exe` (`holdertask`, windows.md
//! §5, §20.4), and the helper's grant command. No console ever flashes up.

use crate::holdertask::{self, Step};
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const NO_WINDOW: u32 = 0x0800_0000;

fn system32(exe: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| r"C:\Windows".into());
    root.join("System32").join(exe)
}

fn schtasks(args: &[String]) -> io::Result<String> {
    let out = Command::new(system32("schtasks.exe"))
        .args(args)
        .creation_flags(NO_WINDOW)
        .output()?;
    let text = holdertask::decode_output(&out.stdout);
    if !out.status.success() {
        let why = holdertask::decode_output(&out.stderr);
        return Err(io::Error::other(format!("schtasks {}: {}", args[0], why.trim())));
    }
    Ok(text)
}

/// The program the registered holder task starts, if there is one.
pub fn registered() -> Option<String> {
    schtasks(&holdertask::simple_args("Query"))
        .ok()
        .and_then(|x| holdertask::task_command(&x))
}

/// Carry out `steps` for the holder copy `want`, copied from `bundled`.
/// `end_pid` ends a holder by pid when its image is the expected one.
pub fn apply(
    steps: &[Step],
    want: &Path,
    bundled: &Path,
    user_sid: &str,
    end_pid: impl Fn(u32) -> io::Result<()>,
) -> io::Result<()> {
    for s in steps {
        match s {
            Step::Copy => {
                let dir = want.parent().ok_or_else(|| io::Error::other("no holder folder"))?;
                std::fs::create_dir_all(dir)?;
                // Copy beside, then rename: a half-copied binary never sits at the task's path.
                let tmp = dir.join("tmuxedo-runner.exe.part");
                std::fs::copy(bundled, &tmp)?;
                std::fs::rename(&tmp, want)?;
            }
            Step::Register => {
                let file = std::env::temp_dir().join(format!("tmuxedo-holder-{}.xml", std::process::id()));
                std::fs::write(&file, holdertask::utf16_file(&holdertask::task_xml(user_sid, want)))?;
                let r = schtasks(&holdertask::create_args(&file));
                let _ = std::fs::remove_file(&file);
                r?;
            }
            Step::EndTask => {
                let _ = schtasks(&holdertask::simple_args("End"));
            }
            Step::EndHolder(pid) => {
                let _ = end_pid(*pid);
            }
            Step::Run => {
                schtasks(&holdertask::simple_args("Run"))?;
            }
            Step::WaitIdle(_) => {}
        }
    }
    Ok(())
}

/// Stop the holder task and remove it (separate-user mode, the kill switch).
pub fn end_and_delete() {
    let _ = schtasks(&holdertask::simple_args("End"));
    let _ = schtasks(&holdertask::simple_args("Delete"));
}

/// Remove holder folders of other builds (a running one stays: Windows refuses).
pub fn remove_stale(local_app_data: &Path, keep: &str) {
    let dir = holdertask::holder_dir(local_app_data);
    let listing: Vec<String> = std::fs::read_dir(&dir)
        .map(|r| r.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    for b in holdertask::stale_builds(&listing, keep) {
        let _ = std::fs::remove_dir_all(dir.join(b));
    }
}

/// `tmuxedo-helper.exe grant|revoke <folder>`, as the owner.
pub fn grant(helper_exe: &Path, grant: bool, folder: &str) -> Result<(), String> {
    let args = crate::helper::grant_args(grant, folder)?;
    let out = Command::new(helper_exe)
        .args(&args)
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| format!("the tmuxedo helper could not be run ({e}); run the installer again"))?;
    crate::helper::grant_outcome(
        out.status.success(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    )
}
