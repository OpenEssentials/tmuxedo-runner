//! Holder updates wait for an idle machine (plan tmuxedo-runner-releases,
//! item holder-idle-restart; a stopgap until the holder re-execs in place,
//! item holder-reexec).
//!
//! A runner update never touches the holder, so terminals survive it. A
//! holder whose code changed (its `holderBuild`, [`tmuxedo_holder::BUILD`],
//! differs from this runner's) needs a restart to pick the change up, and a
//! restart ends every pane, chat and agent process (agents come back by
//! resume). So the runner restarts it only when nothing is in flight: no
//! pane's agent working or blocked on a question, no chat with a turn open,
//! and nobody having typed into a pane or chat for the idle window. Until
//! then it says `holder update waiting: machine busy` and keeps the holder.
//! It restarts at most once per runner process (the restart ends the
//! holder connection, and the runner restarts with it).

use std::time::{Duration, Instant};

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
        !self.restarted && self.have.as_deref().is_some_and(|h| !h.is_empty() && h != self.want)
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

    #[test]
    fn the_idle_window_comes_from_the_environment() {
        assert_eq!(idle_from_env(None), Some(IDLE_DEFAULT));
        assert_eq!(idle_from_env(Some("0")), None);
        assert_eq!(idle_from_env(Some("5")), Some(Duration::from_secs(300)));
        assert_eq!(idle_from_env(Some("x")), Some(IDLE_DEFAULT));
    }
}
