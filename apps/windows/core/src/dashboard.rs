//! The dashboard's model (windows.md §11.4): session cards as on the web
//! (needs-you first), and the tray icon's colour as status.

use crate::supervisor::Status;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

/// One session (pane) on the dashboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Card {
    pub pane_id: String,
    pub workspace_id: String,
    /// The workspace's label ("api").
    pub workspace: String,
    /// The pane's name, else its title, else "shell".
    pub name: String,
    /// "Claude", "Codex", … ; None for a plain shell.
    pub agent: Option<String>,
    /// blocked | working | done | idle; None for a plain shell.
    pub status: Option<String>,
    pub cwd: Option<String>,
    /// The last few lines of its screen (this PC's own runner; never sent anywhere).
    pub preview: Vec<String>,
    /// Where acting on it goes in the browser (a path on the server).
    pub href: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub cards: Vec<Card>,
}

impl Snapshot {
    pub fn needs_you(&self) -> usize {
        self.cards
            .iter()
            .filter(|c| c.status.as_deref() == Some("blocked"))
            .count()
    }
}

fn rank(status: Option<&str>) -> u8 {
    match status {
        Some("blocked") => 0,
        Some("working") => 1,
        Some("done") => 2,
        Some("idle") => 3,
        _ => 4,
    }
}

/// An agent kind in the words the web uses.
pub fn agent_name(kind: &str) -> String {
    match kind {
        "claude" => "Claude".into(),
        "codex" => "Codex".into(),
        "cursor" | "cursor-agent" => "Cursor".into(),
        "gemini" => "Gemini".into(),
        other => {
            let mut c = other.chars();
            match c.next() {
                Some(f) => f.to_uppercase().chain(c).collect(),
                None => "Agent".into(),
            }
        }
    }
}

/// Percent-encode everything but RFC 3986's unreserved characters.
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The terminal page for a pane, or the dashboard when the machine id is unknown.
pub fn pane_href(machine_id: Option<&str>, pane_id: &str) -> String {
    match machine_id.filter(|m| !m.is_empty()) {
        Some(m) => format!("/machines/{}?pane={}", encode(m), encode(pane_id)),
        None => "/".into(),
    }
}

fn text(v: &Value, k: &str) -> Option<String> {
    v[k].as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `workspace.list` + `pane.list` results → cards, needs-you first, then
/// working, done, idle, shells; workspace order within each.
pub fn cards(workspaces: &Value, panes: &Value, machine_id: Option<&str>) -> Vec<Card> {
    let mut ws: HashMap<String, (String, u64)> = HashMap::new();
    for w in workspaces["workspaces"].as_array().into_iter().flatten() {
        if let Some(id) = w["workspace_id"].as_str() {
            let label = text(w, "label").unwrap_or_else(|| id.to_string());
            ws.insert(id.into(), (label, w["number"].as_u64().unwrap_or(u64::MAX)));
        }
    }
    let mut out: Vec<(u8, u64, Card)> = Vec::new();
    for p in panes["panes"].as_array().into_iter().flatten() {
        let Some(id) = p["pane_id"].as_str() else { continue };
        let wid = p["workspace_id"].as_str().unwrap_or_default().to_string();
        let (wlabel, wnum) = ws.get(&wid).cloned().unwrap_or_else(|| (wid.clone(), u64::MAX));
        let agent = p["agent"].as_str().filter(|s| !s.is_empty()).map(agent_name);
        let status = p["agent_status"]
            .as_str()
            .filter(|s| matches!(*s, "blocked" | "working" | "done" | "idle"))
            .map(str::to_string);
        let name = text(p, "label")
            .or_else(|| text(p, "title"))
            .or_else(|| text(p, "terminal_title_stripped"))
            .or_else(|| text(p, "terminal_title"))
            .unwrap_or_else(|| agent.clone().unwrap_or_else(|| "shell".into()));
        let card = Card {
            pane_id: id.into(),
            workspace_id: wid,
            workspace: wlabel,
            name: clip(&clean(&name), 80),
            agent,
            status,
            cwd: text(p, "cwd"),
            preview: vec![],
            href: pane_href(machine_id, id),
        };
        out.push((rank(card.status.as_deref()), wnum, card));
    }
    // Stable: the runner's pane order breaks ties.
    out.sort_by_key(|(r, n, _)| (*r, *n));
    out.into_iter().map(|(_, _, c)| c).collect()
}

/// Control characters out (C0, DEL, C1), as a card shows text, never escapes.
pub fn clean(s: &str) -> String {
    s.chars()
        .filter(|&c| !(c.is_control() && c != '\t'))
        .map(|c| if c == '\t' { ' ' } else { c })
        .collect()
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max - 1).collect();
    t.push('…');
    t
}

/// The last `n` non-blank lines of a screen, cleaned and clipped.
pub fn preview(screen: &str, n: usize) -> Vec<String> {
    let lines: Vec<String> = screen.split('\n').map(|l| clean(l).trim_end().to_string()).collect();
    let end = lines.iter().rposition(|l| !l.is_empty()).map_or(0, |i| i + 1);
    let start = end.saturating_sub(n);
    lines[start..end].iter().map(|l| clip(l, 100)).collect()
}

/// What the tray icon says (its colour) and its tooltip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TrayLevel {
    NotPaired,
    Off,
    Connecting,
    Connected,
    NeedsYou,
    Refused,
}

impl TrayLevel {
    pub fn of(status: Status, needs_you: usize) -> Self {
        match status {
            Status::NotPaired => TrayLevel::NotPaired,
            Status::Off => TrayLevel::Off,
            Status::Refused => TrayLevel::Refused,
            Status::Connecting => TrayLevel::Connecting,
            Status::Connected if needs_you > 0 => TrayLevel::NeedsYou,
            Status::Connected => TrayLevel::Connected,
        }
    }

    /// The dot's colour (RGB): grey, amber, green, blue (needs you), red.
    pub fn rgb(self) -> [u8; 3] {
        match self {
            TrayLevel::NotPaired | TrayLevel::Off => [0x8a, 0x8a, 0x93],
            TrayLevel::Connecting => [0xf5, 0x9e, 0x0b],
            TrayLevel::Connected => [0x16, 0xa3, 0x4a],
            TrayLevel::NeedsYou => [0x25, 0x63, 0xeb],
            TrayLevel::Refused => [0xdc, 0x26, 0x26],
        }
    }

    pub fn tooltip(self, needs_you: usize) -> String {
        match self {
            TrayLevel::NotPaired => "tmuxedo: not paired".into(),
            TrayLevel::Off => "tmuxedo: off".into(),
            TrayLevel::Connecting => "tmuxedo: connecting…".into(),
            TrayLevel::Connected => "tmuxedo: connected".into(),
            TrayLevel::NeedsYou if needs_you == 1 => "tmuxedo: 1 session needs you".into(),
            TrayLevel::NeedsYou => format!("tmuxedo: {needs_you} sessions need you"),
            TrayLevel::Refused => "tmuxedo: this PC was unpaired".into(),
        }
    }
}

/// A `size`×`size` RGBA status dot (anti-aliased edge, transparent corners),
/// drawn over `base` (the app icon's RGBA of the same size) at the lower right.
pub fn badge_icon(base: &[u8], size: u32, rgb: [u8; 3]) -> Vec<u8> {
    let mut out = base.to_vec();
    out.resize((size * size * 4) as usize, 0);
    let r = size as f32 * 0.25;
    let (cx, cy) = (size as f32 - r - 0.5, size as f32 - r - 0.5);
    for y in 0..size {
        for x in 0..size {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            // A one-pixel light ring keeps the dot readable on dark and light taskbars.
            let (col, a) = if d <= r - 1.0 {
                (rgb, 1.0)
            } else if d <= r {
                (rgb, r - d)
            } else if d <= r + 1.0 {
                ([0xff, 0xff, 0xff], (r + 1.0 - d).min(1.0))
            } else {
                continue;
            };
            let i = ((y * size + x) * 4) as usize;
            for k in 0..3 {
                out[i + k] = (col[k] as f32 * a + out[i + k] as f32 * (1.0 - a)).round() as u8;
            }
            out[i + 3] = (255.0 * a + out[i + 3] as f32 * (1.0 - a)).round() as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_titles_and_shells() {
        let ws = json!({ "workspaces": [{ "workspace_id": "w1", "label": "", "number": 1 }] });
        let panes = json!({ "panes": [
            { "pane_id": "w1:p1", "workspace_id": "w1", "label": "reviewer", "title": "t", "agent": "claude", "agent_status": "idle" },
            { "pane_id": "w1:p2", "workspace_id": "w1", "terminal_title": "  vim\u{1b}x  ", "agent_status": "nonsense" },
            { "pane_id": "w1:p3", "workspace_id": "w9" },
            { "workspace_id": "w1" },
        ]});
        let c = cards(&ws, &panes, None);
        assert_eq!(c.len(), 3);
        assert_eq!(
            (c[0].name.as_str(), c[0].agent.as_deref()),
            ("reviewer", Some("Claude"))
        );
        assert_eq!(c[0].workspace, "w1");
        assert_eq!((c[1].name.as_str(), c[1].status.as_deref()), ("vimx", None));
        assert_eq!((c[2].name.as_str(), c[2].workspace.as_str()), ("shell", "w9"));
        assert_eq!(c[0].href, "/");
    }

    #[test]
    fn order_is_needs_you_working_done_idle_shell_then_workspace() {
        let ws = json!({ "workspaces": [
            { "workspace_id": "a", "number": 2 }, { "workspace_id": "b", "number": 1 } ] });
        let p = |id: &str, w: &str, s: Option<&str>| json!({ "pane_id": id, "workspace_id": w, "agent": s.map(|_| "codex"), "agent_status": s });
        let panes = json!({ "panes": [
            p("1", "a", None), p("2", "a", Some("idle")), p("3", "a", Some("done")),
            p("4", "a", Some("working")), p("5", "a", Some("blocked")), p("6", "b", Some("blocked")),
        ]});
        let ids: Vec<_> = cards(&ws, &panes, Some("m")).into_iter().map(|c| c.pane_id).collect();
        assert_eq!(ids, ["6", "5", "4", "3", "2", "1"]);
    }

    #[test]
    fn previews_are_the_last_lines_cleaned() {
        assert_eq!(preview("a\n\u{1b}[31mb\u{7}\n c \t\n\n\n", 2), ["[31mb", " c"]);
        assert!(preview("\n\n", 3).is_empty());
        assert_eq!(preview(&"x".repeat(150), 1)[0].chars().count(), 100);
    }

    #[test]
    fn hrefs_are_encoded() {
        assert_eq!(pane_href(Some("m 1"), "w1:p2"), "/machines/m%201?pane=w1%3Ap2");
        assert_eq!(pane_href(Some(""), "p"), "/");
    }

    #[test]
    fn tray_levels() {
        assert_eq!(TrayLevel::of(Status::Connected, 0), TrayLevel::Connected);
        assert_eq!(TrayLevel::of(Status::Connected, 2), TrayLevel::NeedsYou);
        // Needs-you only counts when the runner is connected (a stale list says nothing).
        assert_eq!(TrayLevel::of(Status::Connecting, 2), TrayLevel::Connecting);
        assert_eq!(
            TrayLevel::of(Status::Refused, 0).tooltip(0),
            "tmuxedo: this PC was unpaired"
        );
        assert_eq!(TrayLevel::NeedsYou.tooltip(2), "tmuxedo: 2 sessions need you");
        assert_ne!(TrayLevel::Connected.rgb(), TrayLevel::Connecting.rgb());
    }

    #[test]
    fn badge_draws_a_dot_in_the_corner_only() {
        let base = vec![0u8; 32 * 32 * 4];
        let img = badge_icon(&base, 32, [0, 200, 0]);
        let px = |x: u32, y: u32| &img[((y * 32 + x) * 4) as usize..((y * 32 + x) * 4 + 4) as usize];
        assert_eq!(px(0, 0), [0, 0, 0, 0]);
        assert_eq!(px(24, 24), [0, 200, 0, 255]);
        assert_eq!(img.len(), 32 * 32 * 4);
    }
}
