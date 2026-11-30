//! "You are being watched" on the machine itself (docs/design/live-view.md
//! §8): when someone new starts watching a live stream, or someone takes
//! control of one, the runner says so on the host. On Linux that is a desktop
//! notification through `notify-send` when it is installed; anywhere else, or
//! without it, only the log line. Best effort: a missing or failing
//! `notify-send` never touches the stream.
//!
//! The names come from the gateway's `live_viewers {who}` (display names,
//! never ids). Someone leaving says nothing; a new name or a new controller
//! does. `TMUXEDO_LIVE_NOTIFY=0` turns the desktop notification off.

use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};

use tmuxedo_protocol::live::LiveViewer;

/// What each stream's viewers were the last time the gateway said.
#[derive(Debug, Default)]
pub struct LiveNotice {
    seen: HashMap<String, HashSet<LiveViewer>>,
}

impl LiveNotice {
    /// The gateway's `live_viewers` for `stream`: the line to show when
    /// someone new watches or takes control, else None.
    pub fn update(&mut self, stream: &str, who: &[LiveViewer]) -> Option<String> {
        let now: HashSet<LiveViewer> = who.iter().cloned().collect();
        let before = self.seen.remove(stream).unwrap_or_default();
        let news = now
            .iter()
            .any(|v| !before.contains(v) && (v.control || !before.iter().any(|b| b.name == v.name)));
        let line = if news { presence_line(who) } else { None };
        if !now.is_empty() {
            self.seen.insert(stream.to_string(), now);
        }
        line
    }

    /// The stream ended: forget who watched it.
    pub fn forget(&mut self, stream: &str) {
        self.seen.remove(stream);
    }

    /// The gateway went away: nobody can be watching.
    pub fn clear(&mut self) {
        self.seen.clear();
    }

    /// Someone (named) watches a stream here. The Mac app shows its menu-bar
    /// dot from the log lines: a presence line turns it on, [`NOBODY`] off.
    pub fn watched(&self) -> bool {
        !self.seen.is_empty()
    }
}

/// Logged when the last viewer of the last stream leaves.
pub const NOBODY: &str = "no one is watching";

fn names(xs: &[&str]) -> String {
    match xs {
        [a] => (*a).to_string(),
        [a, b] => format!("{a} and {b}"),
        [a, rest @ ..] => format!("{a} and {} others", rest.len()),
        [] => String::new(),
    }
}

/// "Controlled by Ada" when someone holds control, else "Watched by Ada" /
/// "Watched by Ada and Lin" / "Watched by Ada and 2 others" (live.ts
/// livePresenceLine, from the machine's side: nobody here is "you").
pub fn presence_line(who: &[LiveViewer]) -> Option<String> {
    let uniq = |control: bool| {
        let mut out: Vec<&str> = Vec::new();
        for v in who.iter().filter(|v| !control || v.control) {
            if !out.contains(&v.name.as_str()) {
                out.push(&v.name);
            }
        }
        out
    };
    let controlling = uniq(true);
    if !controlling.is_empty() {
        return Some(format!("Controlled by {}", names(&controlling)));
    }
    let watching = uniq(false);
    (!watching.is_empty()).then(|| format!("Watched by {}", names(&watching)))
}

/// Desktop notifications on: Linux, and not `TMUXEDO_LIVE_NOTIFY=0`.
pub fn desktop_enabled() -> bool {
    cfg!(target_os = "linux") && tmuxedo_holder::env_os("LIVE_NOTIFY").is_none_or(|v| v != "0")
}

/// Show `line` on the desktop with `notify-send`, if it is there. Never
/// waits for it and never fails: the child is reaped on a thread.
pub fn notify_desktop(line: &str) {
    let Some(bin) = find_on_path("notify-send") else { return };
    let child = Command::new(bin)
        .args(["--app-name=tmuxedo", "--icon=video-display", "tmuxedo live view", line])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut c) = child {
        std::thread::spawn(move || {
            let _ = c.wait();
        });
    }
}

fn find_on_path(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(name: &str, control: bool) -> LiveViewer {
        LiveViewer {
            name: name.into(),
            control,
        }
    }

    #[test]
    fn lines() {
        assert_eq!(presence_line(&[]), None);
        assert_eq!(presence_line(&[v("Ana", false)]).as_deref(), Some("Watched by Ana"));
        assert_eq!(
            presence_line(&[v("Ana", false), v("Ana", false)]).as_deref(),
            Some("Watched by Ana")
        );
        assert_eq!(
            presence_line(&[v("Ana", false), v("Lin", false)]).as_deref(),
            Some("Watched by Ana and Lin")
        );
        assert_eq!(
            presence_line(&[v("Ana", false), v("Lin", false), v("Sam", false)]).as_deref(),
            Some("Watched by Ana and 2 others")
        );
        assert_eq!(
            presence_line(&[v("Ana", false), v("Sam", true)]).as_deref(),
            Some("Controlled by Sam")
        );
    }

    #[test]
    fn says_something_only_when_someone_new_watches_or_takes_control() {
        let mut n = LiveNotice::default();
        let s = "ls_0123456789abcdef";
        // An older gateway names nobody: nothing to say.
        assert_eq!(n.update(s, &[]), None);
        assert_eq!(n.update(s, &[v("Ana", false)]).as_deref(), Some("Watched by Ana"));
        // The same again (another frame of viewers): quiet.
        assert_eq!(n.update(s, &[v("Ana", false)]), None);
        // A second socket of the same person: quiet.
        assert_eq!(n.update(s, &[v("Ana", false), v("Ana", false)]), None);
        assert_eq!(
            n.update(s, &[v("Ana", false), v("Lin", false)]).as_deref(),
            Some("Watched by Ana and Lin")
        );
        assert_eq!(
            n.update(s, &[v("Ana", true), v("Lin", false)]).as_deref(),
            Some("Controlled by Ana")
        );
        // Control handed back, someone leaving: quiet.
        assert_eq!(n.update(s, &[v("Ana", false), v("Lin", false)]), None);
        assert_eq!(n.update(s, &[v("Lin", false)]), None);
        // Everyone gone, then back: said again.
        assert_eq!(n.update(s, &[]), None);
        assert_eq!(n.update(s, &[v("Lin", false)]).as_deref(), Some("Watched by Lin"));
        n.forget(s);
        assert_eq!(n.update(s, &[v("Lin", false)]).as_deref(), Some("Watched by Lin"));
    }

    #[test]
    fn watched_while_anyone_named_watches_any_stream() {
        let mut n = LiveNotice::default();
        assert!(!n.watched());
        n.update("ls_a", &[v("Ana", false)]);
        n.update("ls_b", &[v("Lin", false)]);
        assert!(n.watched());
        n.update("ls_a", &[]);
        assert!(n.watched(), "Lin still watches ls_b");
        n.forget("ls_b");
        assert!(!n.watched());
        n.update("ls_a", &[v("Ana", false)]);
        n.clear();
        assert!(!n.watched());
    }

    #[test]
    fn a_missing_notify_send_is_looked_for_not_run() {
        assert!(find_on_path("tmuxedo-no-such-binary-for-tests").is_none());
    }
}
