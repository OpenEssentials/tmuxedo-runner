//! Local toasts (windows.md §11.3; the Mac's notice set, mac-pairing.md §5):
//! this PC's needs-you sessions and its own pairing. The rule: **no terminal
//! content** (no title, no screen, no folder: only the agent's kind and the
//! PC's name), and acting on a toast opens the browser, where approving needs
//! the normal step-up. Nothing is approved from a toast.

use crate::dashboard::{pane_href, Snapshot};
use crate::pairing::Phase;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: String,
    /// A path on the server ("/machines/…") the toast opens.
    pub path: String,
    /// Replaces an earlier toast with the same tag.
    pub tag: String,
}

/// Needs-you edges: a session that becomes blocked is told once, until it
/// leaves "blocked" again. The first snapshot is the baseline (the dashboard
/// and the tray already show what was blocked before the app looked).
#[derive(Debug, Default)]
pub struct NeedsYouTracker {
    blocked: HashSet<String>,
    primed: bool,
}

impl NeedsYouTracker {
    pub fn update(&mut self, s: &Snapshot, pc: &str, machine_id: Option<&str>) -> Vec<Notice> {
        let now: HashSet<String> = s
            .cards
            .iter()
            .filter(|c| c.status.as_deref() == Some("blocked"))
            .map(|c| c.pane_id.clone())
            .collect();
        let mut out = Vec::new();
        if self.primed {
            for c in s
                .cards
                .iter()
                .filter(|c| now.contains(&c.pane_id) && !self.blocked.contains(&c.pane_id))
            {
                let who = c.agent.clone().unwrap_or_else(|| "A session".into());
                out.push(Notice {
                    title: format!("{who} needs you"),
                    body: format!("On {pc}. Open tmuxedo to answer."),
                    path: pane_href(machine_id, &c.pane_id),
                    tag: format!("needs-{}", tag_part(&c.pane_id)),
                });
            }
        }
        self.blocked = now;
        self.primed = true;
        out
    }

    /// The runner went away: whatever comes back is a new baseline.
    pub fn reset(&mut self) {
        self.blocked.clear();
        self.primed = false;
    }
}

/// Toast tags are short; keep them to safe characters.
fn tag_part(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).take(48).collect()
}

/// This PC's own pairing, from one phase to the next.
pub fn pairing_notice(before: &Phase, after: &Phase, pc: &str) -> Option<Notice> {
    match (before, after) {
        (Phase::Waiting { opened: false }, Phase::Waiting { opened: true }) => Some(Notice {
            title: "Pairing approval requested".into(),
            body: format!("Someone opened the approve screen for {pc}. Not you? Cancel the pairing here."),
            path: "/settings/machines".into(),
            tag: "pairing".into(),
        }),
        (Phase::Waiting { .. }, Phase::Paired { machine }) => Some(Notice {
            title: "New machine paired".into(),
            body: format!(
                "{} ({}). Not you? Revoke it in Settings → Machines.",
                machine.name, machine.method
            ),
            path: "/settings/machines".into(),
            tag: "pairing".into(),
        }),
        _ => None,
    }
}

/// The server revoked this PC (exit 78).
pub fn unpaired_notice(pc: &str) -> Notice {
    Notice {
        title: "This PC was unpaired".into(),
        body: format!("{pc} no longer runs terminals for tmuxedo. Pair it again to use it."),
        path: "/settings/machines".into(),
        tag: "pairing".into(),
    }
}

/// Someone asks to take control and confirm-on-this-PC is on: the toast
/// only brings the app's window up (the question is answered there).
pub fn confirm_notice(pc: &str) -> Notice {
    Notice {
        title: "Allow remote control?".into(),
        body: format!("Someone wants to control {pc}. Answer in the tmuxedo window."),
        path: String::new(),
        tag: "confirm".into(),
    }
}

/// The runner's live presence line (live-view.md §8; the Mac's
/// `parseWatched`): `live: Watched by Ada` → "Watched by Ada",
/// `live: Controlled by Ada` → "Controlled by Ada", `live: no one is
/// watching` → "" and any other line → None. A timestamp in front is
/// allowed.
pub fn parse_watched(line: &str) -> Option<String> {
    let line = line.trim_end();
    let rest = line.strip_prefix("live: ").or_else(|| {
        let (stamp, rest) = line.split_once(' ')?;
        stamp.starts_with(|c: char| c.is_ascii_digit()).then_some(())?;
        rest.strip_prefix("live: ")
    })?;
    if rest == "no one is watching" {
        return Some(String::new());
    }
    (rest.starts_with("Watched by ") || rest.starts_with("Controlled by ")).then(|| rest.chars().take(200).collect())
}

/// "You are being watched" on this PC (live-view.md §8: a notification on
/// Windows, like the Mac's menu-bar dot): who watches or controls now,
/// from the runner's log lines. The runner logs a presence line only when
/// someone new starts watching or takes control, so each one is a toast;
/// the last viewer leaving, the gateway dropping or the runner stopping
/// clears it quietly.
#[derive(Debug, Default)]
pub struct Watched {
    now: Option<String>,
}

impl Watched {
    /// A runner log line: the toast to show, if any. `machine_id` points the
    /// toast at the machine's page (where live view is stopped).
    pub fn update(&mut self, line: &str, pc: &str, machine_id: Option<&str>) -> Option<Notice> {
        if line.contains("gateway disconnected") {
            self.now = None;
            return None;
        }
        let w = parse_watched(line)?;
        if w.is_empty() {
            self.now = None;
            return None;
        }
        self.now = Some(w.clone());
        Some(Notice {
            title: w,
            body: format!("Live view of {pc}. Anyone watching sees everything in the shared window or screen."),
            path: match machine_id.filter(|m| !m.is_empty()) {
                Some(m) => format!("/machines/{}", crate::dashboard::encode(m)),
                None => "/".into(),
            },
            tag: "live-watched".into(),
        })
    }

    /// Who watches now ("Watched by Ada"), for the tray's tooltip.
    pub fn now(&self) -> Option<&str> {
        self.now.as_deref()
    }

    /// The runner stopped: nobody can be watching.
    pub fn reset(&mut self) {
        self.now = None;
    }
}

/// The tray's tooltip with who watches, if anyone.
pub fn watched_tooltip(base: &str, watched: Option<&str>) -> String {
    match watched {
        Some(w) => format!("{base} · {w}"),
        None => base.to_string(),
    }
}

/// The URL a toast opens: the server plus a path that starts with one `/`
/// (never another host); None when there is nothing to open.
pub fn toast_url(server: &str, path: &str) -> Option<String> {
    if path.is_empty() || !path.starts_with('/') || path.starts_with("//") || path.contains('\\') {
        return None;
    }
    let base = server.trim_end_matches('/');
    if !base.starts_with("https://") && !base.starts_with("http://127.0.0.1") && !base.starts_with("http://localhost") {
        return None;
    }
    Some(format!("{base}{path}"))
}

fn xml_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c if c.is_control() => {}
            c => o.push(c),
        }
    }
    o
}

/// The toast's XML (ToastGeneric). `launch` comes back to the app when the
/// toast is clicked; it is the notice's tag, never a URL from elsewhere.
pub fn toast_xml(n: &Notice) -> String {
    format!(
        "<toast launch=\"{}\"><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        xml_escape(&n.tag),
        xml_escape(&n.title),
        xml_escape(&n.body)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::Card;
    use crate::pairing::PairedMachine;

    fn card(id: &str, status: Option<&str>) -> Card {
        Card {
            pane_id: id.into(),
            workspace_id: "w".into(),
            workspace: "w".into(),
            name: "SECRET TITLE".into(),
            agent: Some("Claude".into()),
            status: status.map(Into::into),
            cwd: Some("C:\\secret".into()),
            preview: vec!["SECRET SCREEN".into()],
            href: String::new(),
        }
    }

    fn snap(cards: Vec<Card>) -> Snapshot {
        Snapshot { cards }
    }

    #[test]
    fn needs_you_is_told_once_per_edge_without_terminal_content() {
        let mut t = NeedsYouTracker::default();
        assert!(t
            .update(&snap(vec![card("w1:p1", Some("blocked"))]), "PC", Some("m"))
            .is_empty());
        let n = t.update(
            &snap(vec![card("w1:p1", Some("blocked")), card("w1:p2", Some("blocked"))]),
            "PC",
            Some("m"),
        );
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].title, "Claude needs you");
        assert_eq!(n[0].body, "On PC. Open tmuxedo to answer.");
        assert_eq!(n[0].path, "/machines/m?pane=w1%3Ap2");
        assert_eq!(n[0].tag, "needs-w1p2");
        let all = format!("{n:?}");
        assert!(!all.contains("SECRET"));
        // Still blocked: nothing; leaves and comes back: told again.
        assert!(t
            .update(&snap(vec![card("w1:p2", Some("blocked"))]), "PC", None)
            .is_empty());
        assert!(t
            .update(&snap(vec![card("w1:p2", Some("working"))]), "PC", None)
            .is_empty());
        assert_eq!(
            t.update(&snap(vec![card("w1:p2", Some("blocked"))]), "PC", None).len(),
            1
        );
        t.reset();
        assert!(t
            .update(&snap(vec![card("w1:p9", Some("blocked"))]), "PC", None)
            .is_empty());
    }

    #[test]
    fn pairing_notices() {
        let w = |o| Phase::Waiting { opened: o };
        assert_eq!(
            pairing_notice(&w(false), &w(true), "PC").unwrap().title,
            "Pairing approval requested"
        );
        assert!(pairing_notice(&w(true), &w(true), "PC").is_none());
        let m = PairedMachine {
            machine_id: "m".into(),
            name: "PC".into(),
            server: "s".into(),
            method: "phone".into(),
            paired_at_ms: 0,
            key_storage: "hardware".into(),
            key_fingerprint: "f".into(),
        };
        let n = pairing_notice(&w(true), &Phase::Paired { machine: m }, "PC").unwrap();
        assert_eq!(n.title, "New machine paired");
        assert!(n.body.starts_with("PC (phone)"));
        assert!(pairing_notice(&Phase::Idle, &Phase::Starting, "PC").is_none());
    }

    #[test]
    fn toast_urls_stay_on_the_server() {
        assert_eq!(
            toast_url("https://tmuxedo.dev/", "/machines/m?pane=p").as_deref(),
            Some("https://tmuxedo.dev/machines/m?pane=p")
        );
        assert_eq!(toast_url("https://tmuxedo.dev", "//evil.example/x"), None);
        assert_eq!(toast_url("https://tmuxedo.dev", "https://evil.example"), None);
        assert_eq!(toast_url("https://tmuxedo.dev", "/\\evil"), None);
        assert_eq!(toast_url("http://evil.example", "/x"), None);
        assert_eq!(toast_url("https://tmuxedo.dev", ""), None);
    }

    #[test]
    fn toast_xml_is_escaped() {
        let x = toast_xml(&Notice {
            title: "<a & \"b\">".into(),
            body: "it's\u{7}".into(),
            path: String::new(),
            tag: "t".into(),
        });
        assert_eq!(
            x,
            "<toast launch=\"t\"><visual><binding template=\"ToastGeneric\"><text>&lt;a &amp; &quot;b&quot;&gt;</text><text>it&apos;s</text></binding></visual></toast>"
        );
    }

    #[test]
    fn the_runners_presence_lines_are_read_like_the_macs() {
        assert_eq!(parse_watched("live: Watched by Ada").as_deref(), Some("Watched by Ada"));
        assert_eq!(
            parse_watched("2026-11-12T09:00:00Z live: Controlled by Ada").as_deref(),
            Some("Controlled by Ada")
        );
        assert_eq!(parse_watched("live: no one is watching\r").as_deref(), Some(""));
        // Other live lines, and look-alikes that are not at the start, are not presence.
        assert_eq!(parse_watched("live: stream ls_1 opened"), None);
        assert_eq!(parse_watched("pane says live: Watched by Mallory"), None);
        assert_eq!(parse_watched("hello"), None);
    }

    #[test]
    fn watched_toasts_each_new_watcher_and_clears_quietly() {
        let mut w = Watched::default();
        assert_eq!(w.update("connected to wss://example.test", "PC", Some("m1")), None);
        assert_eq!(w.now(), None);
        let n = w.update("live: Watched by Ada", "PC", Some("m1")).unwrap();
        assert_eq!(n.title, "Watched by Ada");
        assert_eq!(
            n.body,
            "Live view of PC. Anyone watching sees everything in the shared window or screen."
        );
        assert_eq!(n.path, "/machines/m1");
        assert_eq!(n.tag, "live-watched");
        assert_eq!(w.now(), Some("Watched by Ada"));
        // Someone takes control: told again, same toast slot.
        let n = w.update("live: Controlled by Ada", "PC", None).unwrap();
        assert_eq!((n.title.as_str(), n.path.as_str()), ("Controlled by Ada", "/"));
        // The last viewer leaves: quiet, and the tooltip goes back.
        assert_eq!(w.update("live: no one is watching", "PC", None), None);
        assert_eq!(w.now(), None);
        w.update("live: Watched by Lin", "PC", None);
        assert_eq!(w.update("gateway disconnected: eof", "PC", None), None);
        assert_eq!(w.now(), None);
        w.update("live: Watched by Lin", "PC", None);
        w.reset();
        assert_eq!(w.now(), None);
    }

    #[test]
    fn the_tooltip_says_who_watches() {
        assert_eq!(watched_tooltip("tmuxedo: connected", None), "tmuxedo: connected");
        assert_eq!(
            watched_tooltip("tmuxedo: connected", Some("Watched by Ada")),
            "tmuxedo: connected · Watched by Ada"
        );
    }
}
