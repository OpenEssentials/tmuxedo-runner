//! macOS privacy-protected folders (TCC) as a needs-you item (owner
//! 2026-12-04, plan tmuxedo-followups/mac-tcc-prompt; docs/protocol.md
//! "Needs you", docs/design/mac-isolation.md §2.3).
//!
//! macOS keeps ~/Desktop, ~/Documents, ~/Downloads, iCloud Drive
//! (`~/Library/Mobile Documents`) and removable or network volumes
//! (`/Volumes/…`) private until the person allows each program. A terminal or
//! agent on a Mac runner that touches one gets "Operation not permitted"
//! (EPERM) and nothing else: no prompt reaches anyone, because the terminals
//! run under the holder (a launchd job), not under an app in front of them.
//!
//! The runner now notices and says so:
//!
//! 1. **Seen.** A pane's output line, or a failed agent tool's output, that
//!    says "Operation not permitted" and names a path inside one of those
//!    places ([`LineScan`], [`denied_places`]).
//! 2. **Confirmed.** The runner reads that place's folder itself ([`probe`]):
//!    only EPERM counts. That makes the denial the runner's own code identity
//!    (the holder and the runner are one signed binary,
//!    `dev.tmuxedo.mac.runner`), so a grant to it is what would fix the
//!    terminal; EACCES (the separate user's ACLs, by design) or anything else
//!    raises nothing.
//! 3. **Raised.** One machine-level item per place: `kind: error`,
//!    `source: core`, `answerVia: none`, id `privacy-<place>-<ms>`, the
//!    response `dismiss` ("Not now"), `detail {text, privacy {place, path,
//!    pane?, grant}}`. Web and the app show it in Needs you like any other;
//!    the Mac app (Model/PrivacyAsk.swift) reads it from the local socket's
//!    `needs.list` and asks the person at the Mac, opening System Settings at
//!    the right pane. `grant` says what the Mac can offer: `files` (Privacy &
//!    Security → Files and Folders, the per-folder switch) or `none` (the
//!    separate user: the place is out of reach by design, nothing to grant).
//! 4. **Cleared.** Every [`RECHECK`] the open places are read again; once one
//!    opens (the person allowed it) its item closes `by: terminal`. "Not now"
//!    closes it and the place stays quiet for [`QUIET`].
//!
//! Only on macOS (the daemon feeds nothing elsewhere); the logic is pure and
//! tested on every platform with a fake probe.

use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use tmuxedo_protocol::needs::{NeedsResponse, NeedsYou, MAX_TITLE};

/// Item ids start with this.
pub const ID_PREFIX: &str = "privacy-";
/// How often an open place is read again to see whether it was granted.
pub const RECHECK: Duration = Duration::from_secs(5);
/// After "Not now", the place raises nothing for this long.
pub const QUIET: Duration = Duration::from_secs(3600);
/// A place is probed at most this often on new denials (a loop printing the error is not a probe storm).
pub const PROBE_GAP: Duration = Duration::from_secs(2);
/// The words macOS prints for EPERM (strerror(1)), matched without case (zsh says "operation not permitted").
const NEEDLE: &str = "operation not permitted";
/// A pane's unfinished line is kept up to this long (bytes); a longer one is cut.
const MAX_LINE: usize = 2048;
/// Lines one feed hands over, at most (the rest of a flood is dropped).
const MAX_HITS: usize = 8;

/// A privacy-protected place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Place {
    Desktop,
    Documents,
    Downloads,
    ICloud,
    Volume,
}

impl Place {
    pub const ALL: [Place; 5] = [
        Place::Desktop,
        Place::Documents,
        Place::Downloads,
        Place::ICloud,
        Place::Volume,
    ];

    /// The wire name (`detail.privacy.place`; the Mac app maps it to its own Settings link).
    pub fn key(self) -> &'static str {
        match self {
            Place::Desktop => "desktop",
            Place::Documents => "documents",
            Place::Downloads => "downloads",
            Place::ICloud => "icloud",
            Place::Volume => "volume",
        }
    }

    /// How a person names it.
    pub fn label(self) -> &'static str {
        match self {
            Place::Desktop => "your Desktop folder",
            Place::Documents => "your Documents folder",
            Place::Downloads => "your Downloads folder",
            Place::ICloud => "iCloud Drive",
            Place::Volume => "a removable or network volume",
        }
    }

    /// The switch's name in System Settings → Privacy & Security → Files and Folders.
    fn switch(self) -> &'static str {
        match self {
            Place::Desktop => "Desktop Folder",
            Place::Documents => "Documents Folder",
            Place::Downloads => "Downloads Folder",
            Place::ICloud => "iCloud Drive",
            Place::Volume => "Removable Volumes or Network Volumes",
        }
    }
}

/// Which place `path` (absolute, normalised) is in, and the folder to probe for it.
pub fn place_of(path: &Path, home: &Path) -> Option<(Place, PathBuf)> {
    if let Ok(rest) = path.strip_prefix(home) {
        let mut c = rest.components();
        let first = c.next()?.as_os_str().to_str()?;
        let simple = match first {
            "Desktop" => Some(Place::Desktop),
            "Documents" => Some(Place::Documents),
            "Downloads" => Some(Place::Downloads),
            _ => None,
        };
        if let Some(p) = simple {
            return Some((p, home.join(first)));
        }
        if first == "Library" && c.next()?.as_os_str() == "Mobile Documents" {
            return Some((Place::ICloud, home.join("Library/Mobile Documents")));
        }
        return None;
    }
    let rest = path.strip_prefix("/Volumes").ok()?;
    let name = rest.components().next()?.as_os_str();
    let root = Path::new("/Volumes").join(name);
    // The boot volume's link back to `/` is not a separate volume.
    if std::fs::read_link(&root).is_ok_and(|t| t == Path::new("/")) {
        return None;
    }
    Some((Place::Volume, root))
}

/// `..` and `.` out, without touching the disk (a denied folder cannot be canonicalised).
fn normalise(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A word from an error line as a path: absolute, `~/…`, or relative to the pane's folder.
fn as_path(word: &str, cwd: &Path, home: &Path) -> Option<PathBuf> {
    let w = word.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '\'' | '"' | '`' | '‘' | '’' | '“' | '”' | '(' | ')' | '[' | ']' | ',' | ';' | ':'
            )
    });
    if w.is_empty() || w.contains('\0') {
        return None;
    }
    let p = if w == "~" {
        home.to_path_buf()
    } else if let Some(r) = w.strip_prefix("~/") {
        home.join(r)
    } else if w.starts_with('/') {
        PathBuf::from(w)
    } else if cwd.is_absolute() {
        cwd.join(w)
    } else {
        return None;
    };
    Some(normalise(&p))
}

/// The places an error line says were refused: empty unless it says "Operation not permitted".
/// Candidates are the line's `: `-separated parts (paths with spaces: `ls: /Volumes/My Disk: …`)
/// and its words; the first path in a place wins for that place. The pane's own folder counts when
/// the line names no path (`ls` run inside ~/Downloads: `ls: .: Operation not permitted`).
pub fn denied_places(line: &str, cwd: &Path, home: &Path) -> Vec<(Place, PathBuf, PathBuf)> {
    let lower = line.to_lowercase();
    if !lower.contains(NEEDLE) {
        return vec![];
    }
    let skip = |w: &str| {
        let w = w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        matches!(w.as_str(), "operation" | "not" | "permitted" | "error" | "failed")
    };
    let mut found: Vec<(Place, PathBuf, PathBuf)> = vec![];
    // Quoted paths first (Node: `EPERM: operation not permitted, scandir '/Users/…/Mobile Documents/…'`).
    let straight = ['\'', '"'].into_iter().flat_map(|q| line.split(q).skip(1).step_by(2));
    let curly = [('‘', '’'), ('“', '”')].into_iter().flat_map(|(o, c)| {
        line.split(o)
            .skip(1)
            .filter_map(move |r| r.split_once(c).map(|(inside, _)| inside))
    });
    let quoted = straight.chain(curly);
    let parts = line.split(": ").map(str::trim);
    let words = line.split_whitespace();
    for w in quoted.chain(parts).chain(words).filter(|w| !skip(w)) {
        let Some(p) = as_path(w, cwd, home) else { continue };
        let Some((place, root)) = place_of(&p, home) else {
            continue;
        };
        // A bare word ("ls", "notes.txt") counts only when it IS the place (`cd Downloads` in ~): inside a
        // protected folder every word would otherwise read as a file there; the folder itself is the fallback.
        let bare = w.trim_matches(['\'', '"', ':', ',']);
        if !bare.starts_with(['/', '~', '.']) && !bare.contains('/') && p != root {
            continue;
        }
        if !found.iter().any(|(f, _, _)| *f == place) {
            found.push((place, root, p));
        }
    }
    if found.is_empty() {
        if let Some((place, root)) = place_of(&normalise(cwd), home) {
            found.push((place, root, normalise(cwd)));
        }
    }
    found
}

/// What reading a place's folder said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// EPERM: macOS privacy keeps it from this program.
    Denied,
    /// It opened: allowed.
    Open,
    /// Anything else (missing, EACCES from the separate user's ACLs): not this item's business.
    Other,
}

/// Read `root` as this process (the runner's code identity).
pub fn probe(root: &Path) -> Probe {
    match std::fs::read_dir(root) {
        Ok(_) => Probe::Open,
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => Probe::Denied,
        Err(_) => Probe::Other,
    }
}

/// Complete output lines that mention the error, from a pane's byte stream.
#[derive(Debug, Default)]
pub struct LineScan {
    line: Vec<u8>,
    /// Lines found since the daemon last took them.
    pub hits: Vec<String>,
}

impl LineScan {
    /// One chunk of (masked) output. Cheap when the words are not in it.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' || b == b'\r' {
                self.end_line();
            } else if self.line.len() < MAX_LINE {
                self.line.push(b);
            }
        }
    }

    fn end_line(&mut self) {
        if self.line.is_empty() {
            return;
        }
        let text = strip_escapes(&String::from_utf8_lossy(&self.line));
        self.line.clear();
        if self.hits.len() < MAX_HITS && text.to_lowercase().contains(NEEDLE) {
            self.hits.push(text);
        }
    }
}

/// Terminal escape sequences out of a line (colours around an error are common).
pub fn strip_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            if !c.is_control() || c == '\t' {
                out.push(c);
            }
            continue;
        }
        match it.next() {
            Some('[') => {
                // CSI: parameters, then one final byte in @..~
                for d in it.by_ref() {
                    if ('@'..='~').contains(&d) {
                        break;
                    }
                }
            }
            Some(']') => {
                // OSC: to BEL or ST
                while let Some(d) = it.next() {
                    if d == '\x07' || (d == '\x1b' && it.peek() == Some(&'\\')) {
                        if d == '\x1b' {
                            it.next();
                        }
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// An open "allow this place" item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub id: String,
    pub place: Place,
    pub root: PathBuf,
    /// The path the terminal or agent was refused.
    pub path: PathBuf,
    /// The pane (or `chat:<id>`) it happened in.
    pub pane: String,
    pub opened_ms: u64,
}

impl Ask {
    /// The needs-you item (machine-level: a grant is for the whole Mac). `isolated`: the
    /// runner is the separate user, where nothing is granted from here.
    pub fn item(&self, isolated: bool, home: &Path) -> NeedsYou {
        let shown = match self.path.strip_prefix(home) {
            Ok(r) => format!("~/{}", r.display()),
            Err(_) => self.path.display().to_string(),
        };
        let title = format!("macOS blocked tmuxedo from {}", self.place.label());
        let text = if isolated {
            format!(
                "A terminal on this Mac got “Operation not permitted” opening {shown}. Terminals here run as the \
                 separate user “tmuxedo”, which keeps {} out of reach on purpose. To work on these files, move them \
                 into a project folder and grant that folder in the Mac app (Settings → Isolation), or switch this \
                 Mac to Full access.",
                self.place.label()
            )
        } else {
            format!(
                "A terminal on this Mac got “Operation not permitted” opening {shown}: macOS keeps {} private until \
                 you allow it. On the Mac, tmuxedo asks you; or open System Settings → Privacy & Security → Files \
                 and Folders → tmuxedo-runner and turn on {}. This closes by itself once access is allowed.",
                self.place.label(),
                self.place.switch()
            )
        };
        let mut privacy = json!({
            "place": self.place.key(),
            "path": shown,
            "grant": if isolated { "none" } else { "files" },
        });
        if !self.pane.is_empty() {
            privacy["pane"] = json!(self.pane);
        }
        NeedsYou {
            id: self.id.clone(),
            pane_id: crate::needs::MACHINE.into(),
            chat_id: None,
            plugin: crate::needs_files::CORE_PLUGIN.into(),
            kind: "error".into(),
            title: crate::needs::cut(&title, MAX_TITLE),
            detail: Some(json!({ "text": text, "privacy": privacy })),
            context: None,
            risk: "normal".into(),
            risk_class: None,
            why: None,
            responses: vec![NeedsResponse::new("dismiss", "dismiss", "Not now", "none")],
            answer_via: "none".into(),
            fingerprint: None,
            source: "core".into(),
            created_at: crate::util::iso(self.opened_ms),
            expires_at: None,
        }
    }
}

/// The open places and their quiet times: pure over the clock and a probe.
#[derive(Debug, Default)]
pub struct Privacy {
    pub open: BTreeMap<Place, Ask>,
    quiet: BTreeMap<Place, Instant>,
    probed: BTreeMap<Place, Instant>,
}

impl Privacy {
    /// An error line from `pane` (cwd its folder). True when an item opened.
    #[allow(clippy::too_many_arguments)]
    pub fn seen(
        &mut self,
        line: &str,
        cwd: &Path,
        home: &Path,
        pane: &str,
        now: Instant,
        now_ms: u64,
        probe: &dyn Fn(&Path) -> Probe,
    ) -> bool {
        let mut opened = false;
        for (place, root, path) in denied_places(line, cwd, home) {
            if self.open.contains_key(&place) || self.quiet.get(&place).is_some_and(|q| now < *q) {
                continue;
            }
            if self
                .probed
                .get(&place)
                .is_some_and(|t| now.saturating_duration_since(*t) < PROBE_GAP)
            {
                continue;
            }
            self.probed.insert(place, now);
            if probe(&root) != Probe::Denied {
                continue;
            }
            self.open.insert(
                place,
                Ask {
                    id: format!("{ID_PREFIX}{}-{now_ms}", place.key()),
                    place,
                    root,
                    path,
                    pane: pane.to_string(),
                    opened_ms: now_ms,
                },
            );
            opened = true;
        }
        opened
    }

    /// Read every open place again; the ids of those now allowed (closed).
    pub fn recheck(&mut self, probe: &dyn Fn(&Path) -> Probe) -> Vec<String> {
        let granted: Vec<Place> = self
            .open
            .iter()
            .filter(|(_, a)| probe(&a.root) == Probe::Open)
            .map(|(p, _)| *p)
            .collect();
        granted
            .into_iter()
            .filter_map(|p| self.open.remove(&p).map(|a| a.id))
            .collect()
    }

    /// "Not now": close it and keep the place quiet for [`QUIET`].
    pub fn dismiss(&mut self, id: &str, now: Instant) -> bool {
        let Some(place) = self.open.iter().find(|(_, a)| a.id == id).map(|(p, _)| *p) else {
            return false;
        };
        self.open.remove(&place);
        self.quiet.insert(place, now + QUIET);
        true
    }

    pub fn items(&self, isolated: bool, home: &Path) -> Vec<NeedsYou> {
        self.open
            .values()
            .map(|a| a.item(isolated, home))
            .filter(NeedsYou::is_valid)
            .collect()
    }
}

/// Whether this runner is the separate user (docs/design/mac-isolation.md §2): its home is `/Users/tmuxedo`.
pub fn isolated(home: &Path) -> bool {
    home == Path::new("/Users/tmuxedo")
}

/// The home folder privacy places are under.
pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

impl crate::daemon::Daemon {
    /// Error lines a pane printed (crate::pane_rt) or a failed agent tool returned (crate::chat).
    pub(crate) async fn privacy_seen(&mut self, pane: &str, cwd: &Path, lines: Vec<String>) {
        if !cfg!(target_os = "macos") || lines.is_empty() {
            return;
        }
        let home = home();
        let mut opened = false;
        for l in &lines {
            opened |= self
                .privacy
                .seen(l, cwd, &home, pane, Instant::now(), crate::util::now_ms(), &probe);
        }
        if opened {
            for a in self.privacy.open.values() {
                crate::log!(
                    "privacy: macOS refused {} ({}) in {pane}; asking",
                    a.place.key(),
                    a.root.display()
                );
            }
            self.needs_sync(crate::needs::MACHINE).await;
        }
    }

    /// Every slow tick: close the places the person has allowed since.
    pub(crate) async fn privacy_recheck(&mut self) {
        if self.privacy.open.is_empty() {
            return;
        }
        let closed = self.privacy.recheck(&probe);
        for id in &closed {
            crate::log!("privacy: {id} allowed; closing");
            self.needs.hint(id, "terminal", None);
        }
        if !closed.is_empty() {
            self.needs_sync(crate::needs::MACHINE).await;
        }
    }

    pub(crate) fn privacy_items(&self) -> Vec<NeedsYou> {
        let home = home();
        self.privacy.items(isolated(&home), &home)
    }

    /// "Not now" on a privacy item: Some(outcome) when the item is one.
    pub(crate) async fn privacy_respond(&mut self, item: &NeedsYou, r: &NeedsResponse) -> Option<&'static str> {
        if !(item.id.starts_with(ID_PREFIX) && item.source == "core" && item.kind == "error") {
            return None;
        }
        if r.kind != "dismiss" {
            return Some("stale");
        }
        if !self.privacy.dismiss(&item.id, Instant::now()) {
            return Some("stale");
        }
        self.needs.hint(&item.id, "remote", Some(r.id.clone()));
        self.needs_sync(crate::needs::MACHINE).await;
        Some("accepted")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn home() -> PathBuf {
        PathBuf::from("/Users/me")
    }

    fn places(line: &str, cwd: &str) -> Vec<(&'static str, String)> {
        denied_places(line, Path::new(cwd), &home())
            .into_iter()
            .map(|(p, _, path)| (p.key(), path.display().to_string()))
            .collect()
    }

    #[test]
    fn reads_the_shells_and_tools_error_lines_proof_tmuxedo_followups_mac_tcc_prompt() {
        // proof:tmuxedo-followups/mac-tcc-prompt
        assert_eq!(
            places("ls: /Users/me/Downloads: Operation not permitted", "/Users/me"),
            vec![("downloads", "/Users/me/Downloads".into())]
        );
        assert_eq!(
            places("zsh: operation not permitted: ./notes.txt", "/Users/me/Desktop"),
            vec![("desktop", "/Users/me/Desktop/notes.txt".into())]
        );
        assert_eq!(
            places("cd: operation not permitted: Documents", "/Users/me"),
            vec![("documents", "/Users/me/Documents".into())]
        );
        assert_eq!(
            places("cat: '~/Documents/a b.md': Operation not permitted", "/tmp"),
            vec![("documents", "/Users/me/Documents/a b.md".into())]
        );
        assert_eq!(
            places("ls: /Volumes/My Disk/photos: Operation not permitted", "/tmp"),
            vec![("volume", "/Volumes/My Disk/photos".into())]
        );
        assert_eq!(
            places(
                "Error: EPERM: operation not permitted, scandir '/Users/me/Library/Mobile Documents/com~apple~CloudDocs'",
                "/Users/me/src"
            ),
            vec![("icloud", "/Users/me/Library/Mobile Documents/com~apple~CloudDocs".into())]
        );
        // `ls` with no argument inside a protected folder: the pane's folder is the one.
        assert_eq!(
            places("ls: .: Operation not permitted", "/Users/me/Downloads/x"),
            vec![("downloads", "/Users/me/Downloads/x".into())]
        );
        // Not the error, or not a protected place: nothing.
        assert!(places("ls: /Users/me/Downloads: No such file or directory", "/").is_empty());
        assert!(places("rm: /etc/hosts: Operation not permitted", "/Users/me").is_empty());
        assert!(places("cat: ~/.ssh/id: Operation not permitted", "/Users/me").is_empty());
        assert!(places("ls: ../Downloads2: Operation not permitted", "/Users/me/src").is_empty());
        // `..` walks out before the place is decided.
        assert_eq!(
            places("ls: ../Downloads/a: Operation not permitted", "/Users/me/src"),
            vec![("downloads", "/Users/me/Downloads/a".into())]
        );
        // Bare command words in an unprotected folder are not files in a protected one.
        assert!(places("sudo: operation not permitted", "/Users/me").is_empty());
    }

    #[test]
    fn a_line_scanner_takes_whole_lines_without_escapes() {
        let mut s = LineScan::default();
        s.feed(b"\x1b[31mls: /Users/me/Desktop: Operation not perm");
        assert!(s.hits.is_empty(), "not a whole line yet");
        s.feed(b"itted\x1b[0m\r\nok\r\n");
        assert_eq!(s.hits, vec!["ls: /Users/me/Desktop: Operation not permitted"]);
        s.feed(b"\x1b]0;title\x07zsh: operation not permitted: x\n");
        assert_eq!(s.hits[1], "zsh: operation not permitted: x");
        for _ in 0..50 {
            s.feed(b"x: Operation not permitted\n");
        }
        assert_eq!(s.hits.len(), MAX_HITS, "a flood is capped");
    }

    #[test]
    fn opens_only_on_eperm_once_per_place_and_closes_when_allowed() {
        let h = home();
        let state = Cell::new(Probe::Denied);
        let calls = Cell::new(0);
        let probe = |_: &Path| {
            calls.set(calls.get() + 1);
            state.get()
        };
        let mut p = Privacy::default();
        let t0 = Instant::now();
        let line = "ls: /Users/me/Downloads: Operation not permitted";
        assert!(p.seen(line, Path::new("/Users/me"), &h, "w1:p1", t0, 7, &probe));
        let items = p.items(false, &h);
        assert_eq!(items.len(), 1);
        let it = &items[0];
        assert!(it.is_valid(), "{it:?}");
        assert_eq!(it.id, "privacy-downloads-7");
        assert_eq!(it.pane_id, "");
        assert_eq!(it.title, "macOS blocked tmuxedo from your Downloads folder");
        let d = it.detail.as_ref().unwrap();
        assert_eq!(d["privacy"]["place"], "downloads");
        assert_eq!(d["privacy"]["path"], "~/Downloads");
        assert_eq!(d["privacy"]["grant"], "files");
        assert_eq!(d["privacy"]["pane"], "w1:p1");
        assert!(d["text"].as_str().unwrap().contains("Files and Folders"));
        // The same place again: one item, no new probe.
        let n = calls.get();
        assert!(!p.seen(line, Path::new("/"), &h, "w1:p2", t0, 8, &probe));
        assert_eq!(calls.get(), n);
        // Still denied: stays open.
        assert!(p.recheck(&probe).is_empty());
        // Allowed in System Settings: it closes.
        state.set(Probe::Open);
        assert_eq!(p.recheck(&probe), vec!["privacy-downloads-7"]);
        assert!(p.items(false, &h).is_empty());
    }

    #[test]
    fn eacces_or_a_missing_folder_raises_nothing() {
        let h = home();
        let mut p = Privacy::default();
        let line = "ls: /Users/me/Documents: Operation not permitted";
        assert!(!p.seen(line, Path::new("/"), &h, "a", Instant::now(), 1, &|_: &Path| {
            Probe::Other
        }));
        assert!(p.open.is_empty());
        // Probes are spaced: a second line straight after does not read the folder again.
        let calls = Cell::new(0);
        let count = |_: &Path| {
            calls.set(calls.get() + 1);
            Probe::Denied
        };
        let t = Instant::now();
        assert!(!p.seen(line, Path::new("/"), &h, "a", t, 2, &count));
        assert_eq!(calls.get(), 0);
        assert!(p.seen(line, Path::new("/"), &h, "a", t + PROBE_GAP, 3, &count));
    }

    #[test]
    fn not_now_keeps_the_place_quiet_for_an_hour() {
        let h = home();
        let mut p = Privacy::default();
        let t0 = Instant::now();
        let line = "ls: /Users/me/Desktop/a: Operation not permitted";
        let denied = |_: &Path| Probe::Denied;
        p.seen(line, Path::new("/"), &h, "a", t0, 1, &denied);
        assert!(!p.dismiss("privacy-desktop-9", t0));
        assert!(p.dismiss("privacy-desktop-1", t0));
        assert!(!p.seen(line, Path::new("/"), &h, "a", t0 + Duration::from_secs(60), 2, &denied));
        assert!(p.seen(line, Path::new("/"), &h, "a", t0 + QUIET, 3, &denied));
    }

    #[test]
    fn the_separate_user_is_told_why_and_offered_no_grant() {
        let a = Ask {
            id: "privacy-volume-1".into(),
            place: Place::Volume,
            root: "/Volumes/Backup".into(),
            path: "/Volumes/Backup/x".into(),
            pane: String::new(),
            opened_ms: 1,
        };
        let it = a.item(true, Path::new("/Users/tmuxedo"));
        assert!(it.is_valid());
        let d = it.detail.unwrap();
        assert_eq!(d["privacy"]["grant"], "none");
        assert_eq!(d["privacy"]["path"], "/Volumes/Backup/x");
        assert!(d["privacy"].get("pane").is_none());
        assert!(d["text"].as_str().unwrap().contains("Settings → Isolation"));
        assert!(isolated(Path::new("/Users/tmuxedo")));
        assert!(!isolated(Path::new("/Users/me")));
    }

    #[test]
    fn the_probe_tells_eperm_from_other_refusals() {
        let d = std::env::temp_dir().join(format!("tmuxedo-privacy-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(probe(&d), Probe::Open);
        assert_eq!(probe(&d.join("missing")), Probe::Other);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = d.join("locked");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            // EACCES (the separate user's ACLs look like this) is not a privacy refusal. Root reads it anyway.
            assert_ne!(probe(&locked), Probe::Denied);
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn every_place_has_a_valid_item() {
        for place in Place::ALL {
            let a = Ask {
                id: format!("{ID_PREFIX}{}-1", place.key()),
                place,
                root: "/x".into(),
                path: "/x".into(),
                pane: "w1:p1".into(),
                opened_ms: 1,
            };
            assert!(a.item(false, &home()).is_valid(), "{place:?}");
        }
    }
}
