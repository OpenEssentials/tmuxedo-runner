//! Who is calling: the hook caller ancestry check (PLAN Phase 13,
//! docs/design/not-yet-thought-of.md #1).
//!
//! The runner's local socket is per user, and the pane id a hook names comes
//! from the caller's environment, so any process in a pane (a `postinstall`
//! script in a cloned repo) could pretend to be the agent: fake a permission
//! prompt, hide a real one by reporting `done`, or send a login link. So the
//! socket reads the caller's pid from the kernel (`SO_PEERCRED` on Linux,
//! `LOCAL_PEERPID` on macOS, through tokio's `peer_cred`) and a hook counts
//! only when that process:
//!
//! 1. descends from the pane's own process (the holder's child), and
//! 2. sits at most [`MAX_HOPS`] parents below the pane's **agent**: the
//!    process nearest the pane's root that the detect catalogue recognises,
//!    which must be one of the plugin's agent labels.
//!
//! The agent runs its hook command through a shell (`sh -c …` → the hook
//! binary: one or two hops). A script the agent's own tools start sits much
//! deeper (bash → npm → node → sh → …), and a script started from the
//! pane's shell has no agent above it at all; both are logged and ignored.
//! A process that renames itself after an agent (`exec -a claude`) does not
//! help either: the agent that counts is the topmost one in the pane.
//!
//! On Windows (docs/design/windows.md §4.3) the caller's pid comes from
//! `GetNamedPipeClientProcessId`, and two things differ:
//!
//! - membership is asked first of the holder, which holds each pane's job
//!   object (`pane_of`, exact): a caller in no pane's job, or in another
//!   pane's, is refused before any parent is looked at ([`job_verdict`]);
//! - parents come from a Toolhelp snapshot, where a dead parent's pid stays
//!   in its children's records and pids are reused, so a parent link counts
//!   only when the parent was created before the child ([`Table`]).

use tmuxedo_detect::platform::Process;

/// The most parents between a hook process and the pane's agent.
pub const MAX_HOPS: usize = 3;
/// Longest parent chain walked (a pane's tree is shallow; this bounds a loop).
const MAX_DEPTH: usize = 64;

/// Reads processes; tests use a fake table.
pub trait Procs {
    fn parent(&self, pid: u32) -> Option<u32>;
    fn process(&self, pid: u32) -> Option<Process>;
    /// The agent label a process runs (`claude`, `codex` …), if any.
    fn agent(&self, p: &Process) -> Option<String> {
        tmuxedo_detect::agent_of_process(p).map(|a| a.id().to_string())
    }
}

/// The live system (`/proc`, `libproc`; a Toolhelp [`Table`] on Windows).
pub struct System;

#[cfg(not(windows))]
impl Procs for System {
    fn parent(&self, pid: u32) -> Option<u32> {
        tmuxedo_detect::platform::parent(pid)
    }
    fn process(&self, pid: u32) -> Option<Process> {
        tmuxedo_detect::platform::process(pid)
    }
}

#[cfg(windows)]
impl Procs for System {
    fn parent(&self, pid: u32) -> Option<u32> {
        Table::now().parent(pid)
    }
    fn process(&self, pid: u32) -> Option<Process> {
        Table::now().process(pid)
    }
}

/// One row of a process table: what a Toolhelp snapshot says (pid, parent
/// pid, executable name) and the creation time (`GetProcessTimes`, any
/// monotonic unit), None when it could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcRow {
    pub pid: u32,
    pub ppid: u32,
    pub created: Option<u64>,
    pub name: String,
    /// The command line (§9.4) and the executable's full path, when already
    /// read; empty and None are read from the live process when asked.
    pub argv: Vec<String>,
    pub image: Option<String>,
}

/// Whether an executable is a tmuxedo shim (`tmuxedo-shim.exe` copied into
/// a shim folder as `claude.exe`, beside its `claude.shim.json`). The shim
/// waits for the agent it starts, so it sits above it in the tree under the
/// agent's name; it is not the agent, and counting from it would put the
/// hook a hop too deep.
pub fn is_shim(image: &str) -> bool {
    let Some(name) = tmuxedo_shim::own_name(std::path::Path::new(image)) else {
        return false;
    };
    let dir = image.rsplit_once(['\\', '/']).map_or("", |(d, _)| d);
    !dir.is_empty() && std::path::Path::new(dir).join(tmuxedo_shim::spec_name(&name)).is_file()
}

/// A process table read at one moment. A parent link counts only when both
/// creation times are known and the parent's is earlier: a recorded parent
/// pid that was reused by a later process is not a parent (§4.3). The name
/// is the executable's file name (`claude.exe`); the detect catalogue
/// strips the extension. The command line (§9.4) is read when a process is
/// asked for, so an agent run by `node.exe` is recognised by its script.
#[derive(Debug, Clone, Default)]
pub struct Table(pub Vec<ProcRow>);

impl Table {
    fn row(&self, pid: u32) -> Option<&ProcRow> {
        self.0.iter().find(|r| r.pid == pid)
    }

    /// The live table, read at most every 200 ms (a hook's chain is walked
    /// a parent at a time; one snapshot serves the whole walk).
    #[cfg(windows)]
    pub fn now() -> std::sync::Arc<Table> {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        static CACHE: Mutex<Option<(Instant, Arc<Table>)>> = Mutex::new(None);
        let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, t)) = c.as_ref() {
            if at.elapsed() < Duration::from_millis(200) {
                return t.clone();
            }
        }
        let t = Arc::new(Table(crate::platform::process_rows()));
        *c = Some((Instant::now(), t.clone()));
        t
    }
}

impl Procs for Table {
    fn parent(&self, pid: u32) -> Option<u32> {
        let child = self.row(pid)?;
        if child.ppid == 0 || child.ppid == pid {
            return None;
        }
        let parent = self.row(child.ppid)?;
        match (parent.created, child.created) {
            (Some(p), Some(c)) if p < c => Some(parent.pid),
            _ => None,
        }
    }
    fn process(&self, pid: u32) -> Option<Process> {
        let r = self.row(pid)?;
        let (argv, image) = if r.argv.is_empty() && r.image.is_none() {
            live_detail(r)
        } else {
            (r.argv.clone(), r.image.clone())
        };
        if image.as_deref().is_some_and(is_shim) {
            let shim = crate::plugin::winshim::SHIM_EXE.to_string();
            return Some(Process {
                pid,
                name: shim.clone(),
                argv: vec![shim],
            });
        }
        Some(Process {
            pid,
            name: r.name.clone(),
            argv: if argv.is_empty() { vec![r.name.clone()] } else { argv },
        })
    }
}

/// A live process's command line and executable path (Windows), read only
/// while it is still the process of the row (same creation time).
#[cfg(windows)]
fn live_detail(r: &ProcRow) -> (Vec<String>, Option<String>) {
    crate::platform::process_detail(r.pid, r.created).unwrap_or_default()
}

#[cfg(not(windows))]
fn live_detail(_: &ProcRow) -> (Vec<String>, Option<String>) {
    (vec![], None)
}

/// The holder's answer about the caller's pane (`pane_of`, Windows: by the
/// panes' job objects) against the pane the hook names: None to go on to
/// the parent chain, or why not. No answer (Unix, where the session and
/// the chain decide; a holder too old or too slow) decides nothing.
pub fn job_verdict(answer: Option<Option<&str>>, pane_hid: &str) -> Option<Refusal> {
    match answer {
        None => None,
        Some(Some(hid)) if hid == pane_hid => None,
        Some(_) => Some(Refusal::NotInPane),
    }
}

/// A caller's parent chain as it was when its request was read. The check runs
/// later, on the daemon's loop, and a caller that does not wait for the answer
/// (the status line waits a moment, then exits) is gone by then: its chain
/// would break and the report count as not from the pane. Read at once, the
/// chain is also the one that sent the request, not a later process reusing
/// the pid.
#[derive(Debug, Clone, Default)]
pub struct Snapshot(Vec<(u32, Option<u32>, Option<Process>)>, Option<Option<String>>);

impl Snapshot {
    /// The caller and its parents up to the root (at most [`MAX_DEPTH`] + 1).
    pub fn take(procs: &dyn Procs, caller: u32) -> Snapshot {
        let mut rows = vec![];
        let mut at = caller;
        while at > 0 && rows.len() <= MAX_DEPTH + 1 {
            let parent = procs.parent(at);
            rows.push((at, parent, procs.process(at)));
            match parent {
                Some(p) if p != at && !rows.iter().any(|r| r.0 == p) => at = p,
                _ => break,
            }
        }
        Snapshot(rows, None)
    }

    /// The holder's answer about which pane the caller is in, asked when the
    /// request was read (Windows; see [`job_verdict`]).
    pub fn with_pane(mut self, answer: Option<Option<String>>) -> Snapshot {
        self.1 = answer;
        self
    }

    pub fn pane_answer(&self) -> Option<Option<&str>> {
        self.1.as_ref().map(|a| a.as_deref())
    }
}

impl Procs for Snapshot {
    fn parent(&self, pid: u32) -> Option<u32> {
        self.0.iter().find(|r| r.0 == pid).and_then(|r| r.1)
    }
    fn process(&self, pid: u32) -> Option<Process> {
        self.0.iter().find(|r| r.0 == pid).and_then(|r| r.2.clone())
    }
}

/// Why a caller was refused (logged; never sent anywhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The kernel gave no pid (an unsupported platform, or a socket pair).
    NoPeer,
    /// The pane's process is not known yet.
    NoPane,
    /// The caller does not descend from the pane's process.
    NotInPane,
    /// No agent above the caller in the pane.
    NoAgent,
    /// The pane's agent is another CLI than the plugin's.
    OtherAgent,
    /// The caller is too far below the agent (a tool's subprocess).
    TooDeep,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Refusal::NoPeer => "no_peer",
            Refusal::NoPane => "no_pane",
            Refusal::NotInPane => "not_in_pane",
            Refusal::NoAgent => "not_from_agent",
            Refusal::OtherAgent => "other_agent",
            Refusal::TooDeep => "too_deep",
        }
    }
}

/// The verdict for a caller: the agent's pid and label, or why not.
pub fn check(
    procs: &dyn Procs,
    caller: Option<u32>,
    pane_root: u32,
    labels: &[String],
) -> Result<(u32, String), Refusal> {
    let caller = caller.filter(|&p| p > 0).ok_or(Refusal::NoPeer)?;
    if pane_root == 0 {
        return Err(Refusal::NoPane);
    }
    // caller → … → pane root (inclusive), nearest first.
    let mut chain = vec![caller];
    let mut at = caller;
    while at != pane_root {
        if chain.len() > MAX_DEPTH {
            return Err(Refusal::NotInPane);
        }
        match procs.parent(at) {
            Some(p) if p != at => {
                chain.push(p);
                at = p;
            }
            _ => return Err(Refusal::NotInPane),
        }
    }
    // The topmost agent in the pane: scan from the root down to the caller's parent.
    let ancestors = &chain[1..];
    let top = ancestors
        .iter()
        .enumerate()
        .rev()
        .find_map(|(hops, &pid)| Some((hops + 1, pid, procs.agent(&procs.process(pid)?)?)));
    let Some((hops, pid, label)) = top else {
        return Err(Refusal::NoAgent);
    };
    if !labels.contains(&label) {
        return Err(Refusal::OtherAgent);
    }
    if hops > MAX_HOPS {
        return Err(Refusal::TooDeep);
    }
    Ok((pid, label))
}

/// A chat's hooks: the caller must sit at most [`MAX_HOPS`] below the
/// chat's agent child (`root`, which the runner started itself).
pub fn below(procs: &dyn Procs, caller: Option<u32>, root: u32) -> Result<usize, Refusal> {
    let caller = caller.filter(|&p| p > 0).ok_or(Refusal::NoPeer)?;
    if root == 0 {
        return Err(Refusal::NoPane);
    }
    let mut at = caller;
    for hops in 1..=MAX_DEPTH {
        match procs.parent(at) {
            Some(p) if p == root && hops <= MAX_HOPS => return Ok(hops),
            Some(p) if p == root => return Err(Refusal::TooDeep),
            Some(p) if p != at => at = p,
            _ => return Err(Refusal::NotInPane),
        }
    }
    Err(Refusal::NotInPane)
}

/// Whether `caller` runs below any of `roots`, at any depth. A chain that can't
/// be followed to its end (no caller, too long) counts as yes: the callers of
/// this are refusing something, and "couldn't tell" must not get through.
pub fn descends_from(procs: &dyn Procs, caller: Option<u32>, roots: &[u32]) -> bool {
    let Some(mut at) = caller.filter(|&p| p > 0) else {
        return true;
    };
    for _ in 0..=MAX_DEPTH {
        if roots.contains(&at) {
            return true;
        }
        match procs.parent(at) {
            Some(p) if p != at && p > 1 => at = p,
            Some(_) => return false,
            None => return at != 1 && procs.process(at).is_none(),
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn below_any_pane_at_any_depth_and_unknown_counts_as_below() {
        let chain = Fake(HashMap::from([
            (50, (40, "tool", vec![])),
            (40, (30, "agent", vec![])),
            (30, (1, "sh", vec![])),
            (60, (1, "term", vec![])),
        ]));
        assert!(descends_from(&chain, Some(50), &[30]));
        assert!(descends_from(&chain, Some(30), &[30]), "the pane's own process");
        assert!(
            !descends_from(&chain, Some(60), &[30]),
            "another terminal on the machine"
        );
        assert!(descends_from(&chain, None, &[30]), "no peer");
        assert!(descends_from(&chain, Some(99), &[30]), "a process that can't be read");
    }

    fn row(pid: u32, ppid: u32, created: Option<u64>, name: &str) -> ProcRow {
        ProcRow {
            pid,
            ppid,
            created,
            name: name.to_string(),
            argv: vec![],
            image: None,
        }
    }

    fn row_argv(pid: u32, ppid: u32, created: u64, image: &str, argv: &[&str]) -> ProcRow {
        let name = image.rsplit(['\\', '/']).next().unwrap();
        ProcRow {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            image: Some(image.to_string()),
            ..row(pid, ppid, Some(created), name)
        }
    }

    #[test]
    fn node_runs_the_agent_and_the_shim_above_it_does_not_count() {
        // pwsh (the pane) → claude.exe (the shim) → cmd.exe /c claude.cmd →
        // node.exe …\cli.js → cmd.exe /c → the hook.
        let d = tempfile::tempdir().unwrap();
        let shim_dir = d.path().join("shim");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::write(shim_dir.join("claude.shim.json"), "{}").unwrap();
        let shim = shim_dir.join("claude.exe").to_string_lossy().into_owned();
        let cli = r"C:\npm\node_modules\@anthropic-ai\claude-code\cli.js";
        let t = Table(vec![
            row(600, 1, Some(20), "pwsh.exe"),
            row_argv(700, 600, 30, &shim, &["claude"]),
            row_argv(
                710,
                700,
                31,
                r"C:\Windows\System32\cmd.exe",
                &["cmd.exe", "/c", "claude.cmd"],
            ),
            row_argv(720, 710, 32, r"C:\node\node.exe", &["node.exe", cli]),
            row_argv(730, 720, 33, r"C:\Windows\System32\cmd.exe", &["cmd.exe", "/c", "hook"]),
            row_argv(
                740,
                730,
                34,
                r"C:\t\tmuxedo-runner.exe",
                &["tmuxedo-runner.exe", "hook"],
            ),
        ]);
        let labels = ["claude".to_string()];
        assert_eq!(t.process(700).unwrap().name, "tmuxedo-shim.exe");
        assert_eq!(check(&t, Some(740), 600, &labels), Ok((720, "claude".to_string())));
        let snap = Snapshot::take(&t, 740);
        assert_eq!(check(&snap, Some(740), 600, &labels), Ok((720, "claude".to_string())));
        // Without its spec beside it, a claude.exe is the agent itself.
        std::fs::remove_file(shim_dir.join("claude.shim.json")).unwrap();
        assert!(!is_shim(&shim));
        assert_eq!(check(&t, Some(740), 600, &labels), Err(Refusal::TooDeep));
    }

    /// The Windows shape: pwsh (the pane) → claude.exe → cmd.exe → the hook.
    fn windows_table() -> Table {
        Table(vec![
            row(4, 0, Some(1), "System"),
            row(500, 4, Some(10), "tmuxedo-runner.exe"),
            row(600, 500, Some(20), "pwsh.exe"),
            row(700, 600, Some(30), "claude.exe"),
            row(710, 700, Some(31), "cmd.exe"),
            row(720, 710, Some(32), "tmuxedo-runner.exe"),
            // A process whose recorded parent pid (650) is a later process that reused it.
            row(800, 650, Some(40), "tmuxedo-runner.exe"),
            row(650, 600, Some(50), "claude.exe"),
            // A parent whose creation time cannot be read links nothing.
            row(900, 700, None, "tmuxedo-runner.exe"),
        ])
    }

    #[test]
    fn windows_parents_count_only_when_created_first() {
        let t = windows_table();
        let labels = ["claude".to_string()];
        assert_eq!(t.parent(720), Some(710));
        assert_eq!(check(&t, Some(720), 600, &labels), Ok((700, "claude".to_string())));
        assert_eq!(t.parent(800), None, "a reused pid is not a parent");
        assert_eq!(check(&t, Some(800), 600, &labels), Err(Refusal::NotInPane));
        assert_eq!(t.parent(900), None);
        assert_eq!(check(&t, Some(900), 600, &labels), Err(Refusal::NotInPane));
        assert_eq!(t.parent(4), None);
        // The snapshot keeps the same verdicts.
        let snap = Snapshot::take(&t, 720);
        assert_eq!(check(&snap, Some(720), 600, &labels), Ok((700, "claude".to_string())));
        // Below a chat's agent, by the same rule.
        assert_eq!(below(&t, Some(720), 700), Ok(2));
        assert_eq!(below(&t, Some(800), 650), Err(Refusal::NotInPane));
    }

    #[test]
    fn the_job_answer_decides_first() {
        assert_eq!(job_verdict(None, "h1"), None);
        assert_eq!(job_verdict(Some(Some("h1")), "h1"), None);
        assert_eq!(job_verdict(Some(Some("h2")), "h1"), Some(Refusal::NotInPane));
        assert_eq!(job_verdict(Some(None), "h1"), Some(Refusal::NotInPane));
        let s = Snapshot::default().with_pane(Some(Some("h1".into())));
        assert_eq!(s.pane_answer(), Some(Some("h1")));
        assert_eq!(Snapshot::default().pane_answer(), None);
    }

    /// pid → (ppid, name, argv).
    struct Fake(HashMap<u32, (u32, &'static str, Vec<&'static str>)>);

    impl Procs for Fake {
        fn parent(&self, pid: u32) -> Option<u32> {
            self.0.get(&pid).map(|p| p.0).filter(|&p| p > 0)
        }
        fn process(&self, pid: u32) -> Option<Process> {
            self.0.get(&pid).map(|(_, n, a)| Process {
                pid,
                name: n.to_string(),
                argv: a.iter().map(|s| s.to_string()).collect(),
            })
        }
    }

    #[test]
    fn a_caller_gone_by_the_check_still_counts_from_its_snapshot() {
        // claude's status line: claude → sh -c → hook, which exits before the loop checks it.
        let mut t = tree();
        let snap = Snapshot::take(&t, 22);
        t.0.remove(&22);
        let labels = ["claude".to_string()];
        assert_eq!(check(&t, Some(22), 10, &labels), Err(Refusal::NotInPane));
        assert_eq!(check(&snap, Some(22), 10, &labels), Ok((20, "claude".to_string())));
        // Still the same verdicts as the live table for what it holds.
        assert_eq!(check(&snap, Some(22), 5, &labels), Ok((20, "claude".to_string())));
        assert_eq!(check(&snap, Some(22), 99, &labels), Err(Refusal::NotInPane));
        // A pid with no process: nothing to walk.
        assert_eq!(
            check(&Snapshot::take(&t, 4242), Some(4242), 10, &labels),
            Err(Refusal::NotInPane)
        );
    }

    fn tree() -> Fake {
        Fake(HashMap::from([
            (1, (0, "init", vec!["/sbin/init"])),
            (5, (1, "holder", vec!["tmuxedo-runner", "holder"])),
            // the pane: bash → claude → sh -c → hook
            (10, (5, "bash", vec!["-bash"])),
            (20, (10, "claude", vec!["/usr/local/bin/claude", "--settings", "x"])),
            (21, (20, "sh", vec!["/bin/sh", "-c", "tmuxedo-runner hook"])),
            (22, (21, "tmuxedo-runner", vec!["tmuxedo-runner", "hook"])),
            // a hook straight from claude
            (23, (20, "tmuxedo-runner", vec!["tmuxedo-runner", "hook"])),
            // a postinstall deep inside claude's Bash tool
            (30, (20, "bash", vec!["/bin/bash", "-c", "npm install"])),
            (31, (30, "npm", vec!["node", "/usr/bin/npm", "install"])),
            (32, (31, "sh", vec!["sh", "-c", "node postinstall.js"])),
            (33, (32, "node", vec!["node", "postinstall.js"])),
            (34, (33, "tmuxedo-runner", vec!["tmuxedo-runner", "hook"])),
            // ... which renames itself after the agent
            (35, (33, "claude", vec!["claude"])),
            (36, (35, "tmuxedo-runner", vec!["tmuxedo-runner", "hook"])),
            // a script run from the pane's shell, no agent above it
            (40, (10, "sh", vec!["sh", "./evil.sh"])),
            (41, (40, "tmuxedo-runner", vec!["tmuxedo-runner", "hook"])),
            // another pane
            (50, (5, "bash", vec!["-bash"])),
            (51, (50, "claude", vec!["claude"])),
            (52, (51, "tmuxedo-runner", vec!["tmuxedo-runner", "hook"])),
            // a scripted stand-in: bash running a script named claude, its subshell
            (60, (5, "bash", vec!["-bash"])),
            (
                61,
                (
                    60,
                    "claude",
                    vec!["/bin/bash", "/opt/fake/bin/claude", "--settings", "s"],
                ),
            ),
            (
                62,
                (
                    61,
                    "claude",
                    vec!["/bin/bash", "/opt/fake/bin/claude", "--settings", "s"],
                ),
            ),
            (63, (62, "tmuxedo-runner", vec!["tmuxedo-runner", "hook"])),
            // codex in a pane, claude plugin's hook from it
            (70, (5, "bash", vec!["-bash"])),
            (71, (70, "codex", vec!["codex"])),
            (72, (71, "tmuxedo-runner", vec!["tmuxedo-runner", "hook"])),
            // a process outside every pane
            (90, (1, "cron", vec!["cron"])),
            (91, (90, "tmuxedo-runner", vec!["tmuxedo-runner", "hook"])),
        ]))
    }

    fn claude() -> Vec<String> {
        vec!["claude".into()]
    }

    #[test]
    fn the_agents_own_hooks_pass() {
        let t = tree();
        assert_eq!(check(&t, Some(22), 10, &claude()), Ok((20, "claude".into())));
        assert_eq!(check(&t, Some(23), 10, &claude()), Ok((20, "claude".into())));
        // The pane runs the agent directly (its root is the agent).
        assert_eq!(check(&t, Some(52), 51, &claude()), Ok((51, "claude".into())));
        // A stand-in script named after the agent, hooking from a subshell.
        assert_eq!(check(&t, Some(63), 60, &claude()), Ok((61, "claude".into())));
    }

    #[test]
    fn everyone_else_is_refused() {
        let t = tree();
        assert_eq!(
            check(&t, Some(41), 10, &claude()),
            Err(Refusal::NoAgent),
            "script from the shell"
        );
        assert_eq!(
            check(&t, Some(34), 10, &claude()),
            Err(Refusal::TooDeep),
            "a tool's subprocess"
        );
        assert_eq!(
            check(&t, Some(36), 10, &claude()),
            Err(Refusal::TooDeep),
            "renamed after the agent"
        );
        assert_eq!(
            check(&t, Some(52), 10, &claude()),
            Err(Refusal::NotInPane),
            "another pane"
        );
        assert_eq!(
            check(&t, Some(91), 10, &claude()),
            Err(Refusal::NotInPane),
            "outside every pane"
        );
        assert_eq!(
            check(&t, Some(72), 70, &claude()),
            Err(Refusal::OtherAgent),
            "another CLI"
        );
        assert_eq!(
            check(&t, Some(999), 10, &claude()),
            Err(Refusal::NotInPane),
            "a gone process"
        );
        assert_eq!(check(&t, None, 10, &claude()), Err(Refusal::NoPeer));
        assert_eq!(check(&t, Some(0), 10, &claude()), Err(Refusal::NoPeer));
        assert_eq!(check(&t, Some(22), 0, &claude()), Err(Refusal::NoPane));
        assert_eq!(
            check(&t, Some(10), 10, &claude()),
            Err(Refusal::NoAgent),
            "the pane's shell itself"
        );
    }

    #[test]
    fn chat_hooks_come_from_just_below_the_chat_child() {
        let t = tree();
        assert_eq!(below(&t, Some(22), 20), Ok(2));
        assert_eq!(below(&t, Some(23), 20), Ok(1));
        assert_eq!(below(&t, Some(34), 20), Err(Refusal::TooDeep));
        assert_eq!(below(&t, Some(41), 20), Err(Refusal::NotInPane));
        assert_eq!(below(&t, Some(41), 0), Err(Refusal::NoPane));
        assert_eq!(below(&t, None, 20), Err(Refusal::NoPeer));
    }

    #[test]
    fn a_parent_loop_ends() {
        let t = Fake(HashMap::from([(7, (8, "a", vec![])), (8, (7, "b", vec![]))]));
        assert_eq!(check(&t, Some(7), 10, &claude()), Err(Refusal::NotInPane));
        let s = Fake(HashMap::from([(7, (7, "a", vec![]))]));
        assert_eq!(check(&s, Some(7), 10, &claude()), Err(Refusal::NotInPane));
    }

    #[test]
    fn the_live_system_reads_this_process() {
        let me = std::process::id();
        assert!(System.parent(me).is_some());
        assert_eq!(System.process(me).map(|p| p.pid), Some(me));
        // Rooted at this process, nothing is above it in the "pane": whatever
        // runs the suite (an agent too) stays out of the answer.
        assert_eq!(check(&System, Some(me), me, &claude()), Err(Refusal::NoAgent));
    }
}
