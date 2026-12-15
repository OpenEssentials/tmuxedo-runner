//! Holder updates: re-exec in place where the holder can (plan
//! holder-reexec, item rx-rollout), else wait for an idle machine and
//! restart it (plan tmuxedo-runner-releases, item holder-idle-restart).
//!
//! A runner update never touches the holder, so terminals survive it. A
//! holder whose code changed (its `holderBuild`, [`tmuxedo_holder::BUILD`],
//! differs from this runner's) has to pick the change up. [`how`] decides the
//! way, once, when the runner connects:
//!
//! - A holder whose hello lists `reexec` and that reads this build's hand-off
//!   state becomes this runner's binary in place ([`on_connect`]): same pid, and
//!   every pane, chat and agent keeps running, so it does not wait for
//!   anything. A holder without the feature (an older one, macOS until
//!   rx-macos, Windows) never gets the op.
//! - Otherwise, and when a re-exec is refused or does not finish, a restart.
//!
//! A restart ends every pane, chat and agent process (agents come back by
//! resume). So the runner restarts it only when nothing is in flight: no
//! pane's agent working or blocked on a question, no chat with a turn open,
//! and nobody having typed into a pane or chat for the idle window. Until
//! then it says `holder update waiting: machine busy` and keeps the holder.
//! It restarts at most once per runner process (the restart ends the
//! holder connection, and the runner restarts with it).

use std::path::Path;
use std::time::{Duration, Instant};
use tmuxedo_holder::client::{HolderClient, HolderEvent};

/// How long a re-exec may take to hand over (the holder checks the binary
/// and lets running ops finish first) and to answer on its socket again.
pub const REEXEC_WAIT: Duration = Duration::from_secs(60);

/// Whether a holder saying build `have` is other than `want`. A holder older
/// than fingerprints (None or empty) is left alone, like the Mac app's
/// `keepLegacy`.
fn outdated(have: Option<&str>, want: &str) -> bool {
    have.is_some_and(|h| !h.is_empty() && h != want)
}

/// How an outdated holder gets this runner's build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// In place, now: nothing is lost.
    Reexec,
    /// By a restart, once the machine is idle ([`HolderUpdate::step`]).
    IdleRestart,
}

/// What the running holder said in its hello.
#[derive(Debug, Clone, Copy)]
pub struct Hello<'a> {
    pub build: Option<&'a str>,
    pub features: &'a [String],
    /// The hand-off state version its binary reads.
    pub state_version: Option<u32>,
}

impl<'a> Hello<'a> {
    pub fn of(c: &'a HolderClient) -> Self {
        Hello {
            build: c.build.as_deref(),
            features: &c.features,
            state_version: c.state_version,
        }
    }
}

/// The one decision between re-exec and idle restart. None: nothing to do
/// (the holder is current or of an unknown build) or holder updates are off
/// (`on` false: nothing keeps this holder for the runner, see
/// [`restart_mode`], or `TMUXEDO_HOLDER_IDLE_MINS=0`; a runner started by
/// hand never replaces a holder it does not own). Re-exec only when the
/// holder says it takes the op and writes the hand-off state this build
/// (`reads`, [`tmuxedo_holder::state::STATE_VERSION`]) reads: both are read
/// from its hello at run time, so a holder that gains the feature later (macOS
/// with rx-macos) is re-exec'd with no change here, and one without it is
/// restarted as before.
pub fn how(holder: Hello, want: &str, on: bool, reads: u32) -> Option<How> {
    if !on || !outdated(holder.build, want) {
        return None;
    }
    let can = holder
        .features
        .iter()
        .any(|f| f == tmuxedo_holder::wire::FEATURE_REEXEC)
        && holder.state_version == Some(reads);
    Some(if can { How::Reexec } else { How::IdleRestart })
}

/// What [`on_connect`] did about the holder it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// Nothing to do, or holder updates are off ([`how`] said None).
    None,
    /// It cannot re-exec: it restarts once the machine is idle.
    IdleRestart,
    /// It became `exe` in place; the connection returned is the new one.
    InPlace,
    /// A re-exec was due and did not happen (why): the idle restart applies.
    NotInPlace(String),
}

/// The one place an outdated holder is re-exec'd: the decision ([`how`]) and
/// the op together, so no caller sends the op without the checks (a test
/// below fails if the op is sent from anywhere else). Called once, when the
/// runner has connected and before anything is attached. Returns the
/// connection to go on with: a new one after a re-exec, else the one given.
///
/// When the re-exec does not happen the holder still says its old build, so
/// [`HolderUpdate`] restarts it once the machine is idle, as before re-exec
/// existed: it refused and carries on (the connection given still serves), it
/// did not answer within `wait`, or it handed over and did not answer again
/// (the connection given has ended, which the runner sees as a lost holder).
#[allow(clippy::too_many_arguments)]
pub async fn on_connect(
    holder: HolderClient,
    events: Events,
    socket: &Path,
    exe: Result<&Path, String>,
    want: &str,
    on: bool,
    reads: u32,
    wait: Duration,
) -> (HolderClient, Events, Update) {
    match how(Hello::of(&holder), want, on, reads) {
        None => return (holder, events, Update::None),
        Some(How::IdleRestart) => return (holder, events, Update::IdleRestart),
        Some(How::Reexec) => {}
    }
    let done = match exe {
        Ok(exe) => reexec(&holder, socket, exe, wait).await,
        Err(e) => Err(format!("this runner's own path: {e}")),
    };
    match done {
        Ok((c, rx)) => (c, rx, Update::InPlace),
        Err(why) => (holder, events, Update::NotInPlace(why)),
    }
}

/// A holder connection's events.
pub type Events = tokio::sync::mpsc::Receiver<HolderEvent>;

/// The op itself, for [`on_connect`] only: re-exec the holder behind `holder`
/// into `exe` and connect to it again at `socket`. Err says why there is no
/// new connection.
async fn reexec(
    holder: &HolderClient,
    socket: &Path,
    exe: &Path,
    wait: Duration,
) -> Result<(HolderClient, Events), String> {
    use tmuxedo_holder::client::Reexec;
    let until = tokio::time::Instant::now() + wait;
    match tokio::time::timeout_at(until, holder.reexec(exe)).await {
        Ok(Reexec::HandedOver) => {}
        Ok(Reexec::Refused(why)) => return Err(why),
        Err(_) => return Err(format!("no answer in {} s", wait.as_secs())),
    }
    loop {
        match HolderClient::connect(socket, "runner").await {
            Ok(c) => return Ok(c),
            Err(e) if tokio::time::Instant::now() >= until => {
                return Err(format!(
                    "the holder handed over and does not answer at {}: {e}",
                    socket.display()
                ))
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// The default idle window: nobody used a session for this long.
pub const IDLE_DEFAULT: Duration = Duration::from_secs(15 * 60);

/// What is in flight on the machine now.
#[derive(Debug, Clone, Copy)]
pub struct Activity {
    /// Pane agents working or blocked on a question.
    pub agents_busy: usize,
    /// Chats with a turn open.
    pub chats_busy: usize,
    /// The last time a person typed into a pane or a chat.
    pub last_used: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do (holder current, unknown build, off, or already restarted).
    None,
    /// An update is waiting; the text says why (sent the first time only, and
    /// again whenever the reason changes).
    Wait(String),
    /// Restart the holder now.
    Restart { from: String, to: String },
}

#[derive(Debug)]
pub struct HolderUpdate {
    /// The running holder's build (None: a holder older than fingerprints;
    /// left alone like the Mac app's `keepLegacy`).
    have: Option<String>,
    want: String,
    /// None = off (no supervisor would bring the holder back, or the Mac app
    /// manages it).
    idle: Option<Duration>,
    said: Option<String>,
    restarted: bool,
}

impl HolderUpdate {
    pub fn new(have: Option<String>, want: &str, idle: Option<Duration>) -> Self {
        HolderUpdate {
            have,
            want: want.into(),
            idle,
            said: None,
            restarted: false,
        }
    }

    /// Whether the running holder is older than this runner's build.
    pub fn pending(&self) -> bool {
        !self.restarted && outdated(self.have.as_deref(), &self.want)
    }

    /// The reason an update waits and a key for its kind (what is busy, not
    /// the counts or minutes), or None when the machine is idle.
    pub fn busy_reason(a: &Activity, idle: Duration, now: Instant) -> Option<(String, String)> {
        let mut why = vec![];
        let mut kind = String::new();
        if a.agents_busy > 0 {
            kind.push('a');
            why.push(plural(a.agents_busy, "agent working", "agents working"));
        }
        if a.chats_busy > 0 {
            kind.push('c');
            why.push(plural(a.chats_busy, "chat turn running", "chat turns running"));
        }
        let quiet = now.saturating_duration_since(a.last_used);
        if quiet < idle {
            kind.push('u');
            why.push(format!(
                "used {} min ago (waits for {} min idle)",
                quiet.as_secs() / 60,
                idle.as_secs().div_ceil(60)
            ));
        }
        (!why.is_empty()).then(|| (kind, why.join(", ")))
    }

    pub fn step(&mut self, a: &Activity, now: Instant) -> Step {
        let Some(idle) = self.idle else { return Step::None };
        if !self.pending() {
            return Step::None;
        }
        match Self::busy_reason(a, idle, now) {
            Some((kind, why)) => {
                let text = format!("holder update waiting: machine busy ({why})");
                // Said once per kind of reason, not every tick (counts and minutes change).
                if self.said.as_deref() == Some(kind.as_str()) {
                    return Step::None;
                }
                self.said = Some(kind);
                Step::Wait(text)
            }
            None => {
                self.restarted = true;
                Step::Restart {
                    from: self.have.clone().unwrap_or_default(),
                    to: self.want.clone(),
                }
            }
        }
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// Who brings the holder back after the runner ends it for an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    /// The runner's own service (`tmuxedo-runner install`): its systemd unit
    /// or launch agent restarts the holder and the runner together.
    Service,
    /// A desktop app keeps the holder (tmuxedo for Mac: launchd's KeepAlive on
    /// the holder agent or the separate user's daemon, both started from the
    /// app's current binary; a profile copy's runner starts its own): the
    /// runner ends the holder (SIGTERM), loses it and exits, and the app
    /// starts the runner again.
    Signal,
    /// The Windows app's `\tmuxedo\holder` logon task, which the app has
    /// already pointed at this build's holder copy: end the task and the
    /// holder, then run the task.
    Task,
}

/// How this runner restarts an outdated holder, or None (off). A runner the
/// app manages (`--managed`) restarts it only when the app says how, in
/// `TMUXEDO_HOLDER_RESTART` (`signal` | `task`): an app that does not say so
/// restarts the holder itself. Otherwise only when the runner's own service
/// keeps the holder.
pub fn restart_mode(managed: bool, own_service: bool, app_says: Option<&str>) -> Option<Restart> {
    if managed {
        return match app_says.map(str::trim) {
            Some("signal") => Some(Restart::Signal),
            Some("task") => Some(Restart::Task),
            _ => None,
        };
    }
    own_service.then_some(Restart::Service)
}

/// The idle window from `TMUXEDO_HOLDER_IDLE_MINS` (`0` turns idle restarts
/// off), else [`IDLE_DEFAULT`].
pub fn idle_from_env(v: Option<&str>) -> Option<Duration> {
    match v.map(str::trim).and_then(|s| s.parse::<u64>().ok()) {
        Some(0) => None,
        Some(m) => Some(Duration::from_secs(m * 60)),
        None => Some(IDLE_DEFAULT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: Duration = Duration::from_secs(600);

    fn act(agents: usize, chats: usize, used_ago: Duration, now: Instant) -> Activity {
        Activity {
            agents_busy: agents,
            chats_busy: chats,
            last_used: now - used_ago,
        }
    }

    #[test]
    fn busy_machine_keeps_an_old_holder_and_the_same_machine_idle_restarts_it_once() {
        // proof:tmuxedo-runner-releases/holder-idle-restart
        let t0 = Instant::now() + Duration::from_secs(3600);
        let mut u = HolderUpdate::new(Some("h_old".into()), "h_new", Some(IDLE));
        assert!(u.pending());

        // An agent mid-turn: wait, and say so once.
        match u.step(&act(1, 0, Duration::from_secs(3000), t0), t0) {
            Step::Wait(t) => assert!(
                t.starts_with("holder update waiting: machine busy (1 agent working"),
                "{t}"
            ),
            s => panic!("{s:?}"),
        }
        assert_eq!(u.step(&act(1, 0, Duration::from_secs(3000), t0), t0), Step::None);
        // A chat turn running, nothing else: still waits (a new reason is said).
        assert!(
            matches!(u.step(&act(0, 1, Duration::from_secs(3000), t0), t0), Step::Wait(t) if t.contains("1 chat turn running"))
        );
        // Idle agents and chats but someone typed 2 minutes ago: waits.
        assert!(
            matches!(u.step(&act(0, 0, Duration::from_secs(120), t0), t0), Step::Wait(t) if t.contains("used 2 min ago"))
        );
        assert!(u.pending());

        // Idle for the whole window: restart, exactly once.
        let t1 = t0 + IDLE;
        assert_eq!(
            u.step(&act(0, 0, IDLE, t1), t1),
            Step::Restart {
                from: "h_old".into(),
                to: "h_new".into()
            }
        );
        assert!(!u.pending());
        assert_eq!(u.step(&act(0, 0, IDLE * 2, t1), t1), Step::None);
    }

    #[test]
    fn a_current_legacy_or_unsupervised_holder_is_left_alone() {
        let now = Instant::now() + Duration::from_secs(3600);
        let idle = act(0, 0, Duration::from_secs(3600), now);
        assert_eq!(
            HolderUpdate::new(Some("h1".into()), "h1", Some(IDLE)).step(&idle, now),
            Step::None
        );
        assert_eq!(HolderUpdate::new(None, "h1", Some(IDLE)).step(&idle, now), Step::None);
        assert_eq!(
            HolderUpdate::new(Some("".into()), "h1", Some(IDLE)).step(&idle, now),
            Step::None
        );
        assert_eq!(
            HolderUpdate::new(Some("h0".into()), "h1", None).step(&idle, now),
            Step::None
        );
    }

    #[test]
    fn an_app_managed_runner_restarts_the_holder_only_the_way_its_app_says() {
        // proof:tmuxedo-runner-releases/holder-idle-restart-apps
        // tmuxedo for Mac and Windows: the app keeps an outdated holder and
        // hands the restart to the runner, which waits for an idle machine.
        assert_eq!(restart_mode(true, false, Some("signal")), Some(Restart::Signal));
        assert_eq!(restart_mode(true, false, Some("task")), Some(Restart::Task));
        // An app that does not say (an older app restarts its holder itself): off.
        assert_eq!(restart_mode(true, false, None), None);
        assert_eq!(restart_mode(true, true, Some("systemd")), None);
        // The runner's own service.
        assert_eq!(restart_mode(false, true, None), Some(Restart::Service));
        assert_eq!(restart_mode(false, true, Some("signal")), Some(Restart::Service));
        assert_eq!(restart_mode(false, false, None), None);

        // Busy with an old holder under the app: kept; idle: restarted once.
        let t0 = Instant::now() + Duration::from_secs(3600);
        let mut u = HolderUpdate::new(Some("h_old".into()), "h_new", Some(IDLE));
        assert!(matches!(u.step(&act(0, 1, IDLE, t0), t0), Step::Wait(_)));
        assert!(matches!(u.step(&act(0, 0, IDLE, t0), t0), Step::Restart { .. }));
        assert_eq!(u.step(&act(0, 0, IDLE, t0), t0), Step::None);
    }

    fn hello<'a>(build: Option<&'a str>, features: &'a [String], state_version: Option<u32>) -> Hello<'a> {
        Hello {
            build,
            features,
            state_version,
        }
    }

    #[test]
    fn an_outdated_holder_that_can_is_reexeced_and_any_other_waits_for_idle() {
        // proof:holder-reexec/rx-rollout
        let can: Vec<String> = ["keep_env", "resume_state", "reexec"].map(String::from).into();
        let cannot: Vec<String> = ["keep_env", "resume_state"].map(String::from).into();
        let old = Some("h_old");

        // Says reexec and writes the state this build reads: in place, now.
        assert_eq!(how(hello(old, &can, Some(1)), "h_new", true, 1), Some(How::Reexec));
        // No reexec in its hello (an older holder, macOS, Windows): idle restart.
        assert_eq!(
            how(hello(old, &cannot, Some(1)), "h_new", true, 1),
            Some(How::IdleRestart)
        );
        assert_eq!(how(hello(old, &[], None), "h_new", true, 1), Some(How::IdleRestart));
        // Another hand-off state version than this build reads: idle restart.
        assert_eq!(how(hello(old, &can, Some(1)), "h_new", true, 2), Some(How::IdleRestart));
        assert_eq!(how(hello(old, &can, None), "h_new", true, 1), Some(How::IdleRestart));
        // Current, or of an unknown build: left alone.
        assert_eq!(how(hello(Some("h_new"), &can, Some(1)), "h_new", true, 1), None);
        assert_eq!(how(hello(None, &can, Some(1)), "h_new", true, 1), None);
        assert_eq!(how(hello(Some(""), &can, Some(1)), "h_new", true, 1), None);
        // Holder updates off (a runner by hand, an app that restarts it itself): never.
        assert_eq!(how(hello(old, &can, Some(1)), "h_new", false, 1), None);
        assert_eq!(how(hello(old, &cannot, Some(1)), "h_new", false, 1), None);

        // The feature name is the holder's own, and this build's holder says
        // it only where it re-execs.
        assert_eq!(tmuxedo_holder::wire::FEATURE_REEXEC, "reexec");
        let mine: Vec<String> = tmuxedo_holder::wire::HOLDER_FEATURES
            .iter()
            .map(|f| f.to_string())
            .collect();
        let state = tmuxedo_holder::state::STATE_VERSION;
        assert_eq!(
            how(hello(old, &mine, Some(state)), "h_new", true, state),
            Some(if cfg!(target_os = "linux") {
                How::Reexec
            } else {
                How::IdleRestart
            })
        );
    }

    /// One path sends the re-exec op: [`on_connect`], which holds the checks.
    #[test]
    fn only_on_connect_sends_the_reexec_op() {
        // proof:holder-reexec/rx-rollout
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut files = Vec::new();
        for c in std::fs::read_dir(crates).unwrap() {
            let src = c.unwrap().path().join("src");
            if src.is_dir() {
                walk(&src, &mut files);
            }
        }
        assert!(files.len() > 20, "the crates' sources were not found");
        // Split so this test's own text is not a hit.
        let (op, call) = (["Request::", "Reexec {"].concat(), [".ree", "xec("].concat());
        let rel = |p: &std::path::Path| p.strip_prefix(crates).unwrap().to_string_lossy().replace('\\', "/");
        let hits = |needle: &str| -> Vec<(String, usize)> {
            let mut v: Vec<(String, usize)> = files
                .iter()
                .map(|p| (rel(p), std::fs::read_to_string(p).unwrap().matches(needle).count()))
                .filter(|(_, n)| *n > 0)
                .collect();
            v.sort();
            v
        };
        // The wire message is built by the client's method alone (the holder's
        // server and the wire tests match or encode it, they do not send it).
        assert_eq!(
            hits(&op),
            [
                ("holder/src/client.rs".to_string(), 1),
                ("holder/src/server.rs".to_string(), 3),
                ("holder/src/wire.rs".to_string(), 1),
            ],
            "Request::Reexec is built in a new place: go through holder_update::on_connect"
        );
        // And that method is called by on_connect's own helper alone.
        assert_eq!(
            hits(&call),
            [("runner/src/holder_update.rs".to_string(), 1)],
            "HolderClient::reexec is called outside holder_update::on_connect"
        );
        // The helper is private and has one caller.
        let me = std::fs::read_to_string(crates.join("runner/src/holder_update.rs")).unwrap();
        assert!(me.contains("\nasync fn reexec("), "reexec stays private to this module");
        assert_eq!(me.matches(["= ree", "xec(&holder"].concat().as_str()).count(), 0);
        assert_eq!(me.matches(["ree", "xec(&holder, socket"].concat().as_str()).count(), 1);
    }

    #[test]
    fn a_reexec_that_did_not_happen_leaves_the_idle_restart_in_force() {
        // proof:holder-reexec/rx-rollout
        // The runner keeps the old build in its HolderUpdate when the holder
        // refused: busy waits, idle restarts, as before re-exec existed.
        let t0 = Instant::now() + Duration::from_secs(3600);
        let mut u = HolderUpdate::new(Some("h_old".into()), "h_new", Some(IDLE));
        assert!(matches!(u.step(&act(1, 0, IDLE, t0), t0), Step::Wait(_)));
        assert!(matches!(u.step(&act(0, 0, IDLE, t0), t0), Step::Restart { .. }));
        // After a re-exec the hello says the new build: nothing is pending.
        let mut u = HolderUpdate::new(Some("h_new".into()), "h_new", Some(IDLE));
        assert!(!u.pending());
        assert_eq!(u.step(&act(0, 0, IDLE, t0), t0), Step::None);
    }

    #[test]
    fn the_idle_window_comes_from_the_environment() {
        assert_eq!(idle_from_env(None), Some(IDLE_DEFAULT));
        assert_eq!(idle_from_env(Some("0")), None);
        assert_eq!(idle_from_env(Some("5")), Some(Duration::from_secs(300)));
        assert_eq!(idle_from_env(Some("x")), Some(IDLE_DEFAULT));
    }
}
