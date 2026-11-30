//! Confirm on this PC (windows.md §8.3; the Mac's `ConfirmBroker`,
//! mac-isolation.md §3): the app's half.
//!
//! The RUNNER decides (it holds remote control until allowed, and drops it on
//! Deny or a timeout); the broker only asks the person and keeps the answer
//! until the runner polls, over the signer pipe:
//!
//!   runner → `{"op":"confirm","pane":…,"what":…,"timeout":<s>}` ← `{"ticket":…}`
//!   runner → `{"op":"confirm_poll","ticket":…}` ← `{"state":"pending|allow|deny|timeout"}`
//!
//! A question nobody answers within its timeout is a Deny, decided here as
//! well as in the runner.

use serde::Serialize;
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    Pending,
    Allow,
    Deny,
    Timeout,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Allow => "allow",
            State::Deny => "deny",
            State::Timeout => "timeout",
        }
    }
}

/// One open question, as the window shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub ticket: String,
    pub pane: String,
    pub what: String,
    pub asked_ms: u64,
    pub deadline_ms: u64,
}

/// Open questions at once; a runner asks one at a time, so more means something is wrong.
pub const MAX_OPEN: usize = 4;
/// Decided questions are remembered this long for the runner's last poll.
pub const KEEP_DECIDED_MS: u64 = 120_000;

type Clock = Box<dyn Fn() -> u64 + Send + Sync>;
type Tickets = Box<dyn Fn() -> String + Send + Sync>;

struct Entry {
    q: Question,
    state: State,
    decided_ms: Option<u64>,
}

pub struct ConfirmBroker {
    now_ms: Clock,
    ticket: Tickets,
    open: Mutex<HashMap<String, Entry>>,
    /// Called (without the lock) whenever the open questions change.
    on_change: Box<dyn Fn() + Send + Sync>,
}

impl ConfirmBroker {
    pub fn new(
        now_ms: impl Fn() -> u64 + Send + Sync + 'static,
        ticket: impl Fn() -> String + Send + Sync + 'static,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            now_ms: Box::new(now_ms),
            ticket: Box::new(ticket),
            open: Mutex::new(HashMap::new()),
            on_change: Box::new(on_change),
        }
    }

    /// Text from the runner is shown, so it is bounded and has no controls.
    fn clean(s: &str, max: usize) -> String {
        s.chars().filter(|c| !c.is_control()).take(max).collect()
    }

    /// Lapse what timed out and drop old decisions; true if anything pending lapsed.
    fn expire(&self, m: &mut HashMap<String, Entry>, now: u64) -> bool {
        let mut lapsed = false;
        for e in m.values_mut() {
            if e.state == State::Pending && now >= e.q.deadline_ms {
                e.state = State::Timeout;
                e.decided_ms = Some(now);
                lapsed = true;
            }
        }
        m.retain(|_, e| e.decided_ms.is_none_or(|d| now < d + KEEP_DECIDED_MS));
        lapsed
    }

    pub fn ask(&self, pane: &str, what: &str, timeout_s: u64) -> Result<String, &'static str> {
        let now = (self.now_ms)();
        let t = {
            let mut m = self.open.lock().unwrap();
            self.expire(&mut m, now);
            if m.values().filter(|e| e.state == State::Pending).count() >= MAX_OPEN {
                return Err("too many questions open");
            }
            let t = (self.ticket)();
            let q = Question {
                ticket: t.clone(),
                pane: Self::clean(pane, 64),
                what: Self::clean(what, 48),
                asked_ms: now,
                deadline_ms: now + timeout_s.clamp(5, 300) * 1000,
            };
            m.insert(
                t.clone(),
                Entry {
                    q,
                    state: State::Pending,
                    decided_ms: None,
                },
            );
            t
        };
        (self.on_change)();
        Ok(t)
    }

    /// What the runner's poll gets; an unknown ticket is a Deny.
    pub fn poll(&self, ticket: &str) -> State {
        let (s, lapsed) = {
            let mut m = self.open.lock().unwrap();
            let lapsed = self.expire(&mut m, (self.now_ms)());
            (m.get(ticket).map_or(State::Deny, |e| e.state), lapsed)
        };
        if lapsed {
            (self.on_change)();
        }
        s
    }

    /// The person's answer; only a pending, unexpired question takes one.
    pub fn answer(&self, ticket: &str, allow: bool) -> State {
        let s = {
            let mut m = self.open.lock().unwrap();
            let now = (self.now_ms)();
            self.expire(&mut m, now);
            match m.get_mut(ticket) {
                Some(e) if e.state == State::Pending => {
                    e.state = if allow { State::Allow } else { State::Deny };
                    e.decided_ms = Some(now);
                    e.state
                }
                Some(e) => e.state,
                None => State::Deny,
            }
        };
        (self.on_change)();
        s
    }

    /// The questions still waiting for the person, oldest first.
    pub fn pending(&self) -> Vec<Question> {
        let mut m = self.open.lock().unwrap();
        self.expire(&mut m, (self.now_ms)());
        let mut v: Vec<Question> = m
            .values()
            .filter(|e| e.state == State::Pending)
            .map(|e| e.q.clone())
            .collect();
        v.sort_by_key(|q| q.asked_ms);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn broker() -> (ConfirmBroker, Arc<AtomicU64>, Arc<AtomicUsize>) {
        let clock = Arc::new(AtomicU64::new(1_000));
        let changes = Arc::new(AtomicUsize::new(0));
        let n = AtomicU64::new(0);
        let (c, ch) = (clock.clone(), changes.clone());
        let b = ConfirmBroker::new(
            move || c.load(Ordering::SeqCst),
            move || format!("t{}", n.fetch_add(1, Ordering::SeqCst)),
            move || {
                ch.fetch_add(1, Ordering::SeqCst);
            },
        );
        (b, clock, changes)
    }

    #[test]
    fn ask_answer_poll() {
        let (b, _, changes) = broker();
        let t = b.ask("w1:p1", "typing", 30).unwrap();
        assert_eq!(b.poll(&t), State::Pending);
        assert_eq!(b.pending()[0].what, "typing");
        assert_eq!(b.answer(&t, true), State::Allow);
        assert_eq!(b.poll(&t), State::Allow);
        // A decided question takes no second answer.
        assert_eq!(b.answer(&t, false), State::Allow);
        assert!(b.pending().is_empty());
        assert!(changes.load(Ordering::SeqCst) >= 2);
        assert_eq!(b.poll("unknown"), State::Deny);
    }

    #[test]
    fn silence_is_a_deny_and_old_answers_are_forgotten() {
        let (b, clock, _) = broker();
        let t = b.ask("p", "w", 1).unwrap(); // clamped to 5 s
        clock.fetch_add(4_999, Ordering::SeqCst);
        assert_eq!(b.poll(&t), State::Pending);
        clock.fetch_add(1, Ordering::SeqCst);
        assert_eq!(b.poll(&t), State::Timeout);
        assert_eq!(b.answer(&t, true), State::Timeout, "too late to allow");
        clock.fetch_add(KEEP_DECIDED_MS, Ordering::SeqCst);
        assert_eq!(b.poll(&t), State::Deny);
    }

    #[test]
    fn questions_are_bounded() {
        let (b, _, _) = broker();
        for _ in 0..MAX_OPEN {
            b.ask("p", "w", 30).unwrap();
        }
        assert!(b.ask("p", "w", 30).is_err());
        let long = "x\u{1b}".repeat(200);
        let (b, _, _) = broker();
        b.ask(&long, &long, 30).unwrap();
        let q = &b.pending()[0];
        assert_eq!((q.pane.len(), q.what.len()), (64, 48));
        assert!(!q.pane.contains('\u{1b}'));
    }
}
