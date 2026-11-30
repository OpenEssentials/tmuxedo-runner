//! The live-source contract (docs/design/live-view.md §7): what a source
//! plugin supplies, and the rules the **host** enforces whatever the plugin
//! does.
//!
//! A source plugin is a manifest of `kind = "live-source"` (crate::plugin::
//! manifest, `[live] kinds`, capabilities `live.capture` / `live.input` /
//! `live.devices`) plus a Rust implementation of [`LiveSource`]. In v1 every
//! live source is built in (crate::plugin::builtin::live_packages); the
//! test pattern is the first.
//!
//! The host ([`Plugged`], [`Sources`], and the stream state in crate::live)
//! enforces:
//! - a source lists only the kinds it declares, with ids `<kind>:…`, and
//!   never one of tmuxedo's own windows ([`own_window`]); a source it did
//!   not list cannot be opened;
//! - pictures are taken only while a stream has a viewer or agents are let
//!   in (crate::live `Stream::may_capture`);
//! - a source without `live.input` never receives input, and nobody can
//!   take control of (or let agents into) its streams;
//! - input only while a person has control, or agents are let in and not
//!   paused (crate::live, crate::live_tools);
//! - device actions only for a plugin with `live.devices`.

use crate::plugin::manifest::{Manifest, LIVE_DEVICES, LIVE_INPUT};
use crate::plugin::sign::Files;
use tmuxedo_protocol::live::{self as wire, LiveEvent, PointerAction};

/// One entry of `live.sources` as a plugin lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceInfo {
    /// `<kind>:<rest>`, [`wire::valid_source_id`].
    pub id: String,
    /// One of the plugin's `[live] kinds`.
    pub kind: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// The application that owns a window (name or bundle id), when known.
    pub app: Option<String>,
    /// The process that owns a window, when known.
    pub pid: Option<u32>,
    /// A small picture (`image/bmp`), or none.
    pub thumbnail: Option<Vec<u8>>,
}

/// One open capture. The host keeps the stream state (viewers, control,
/// agents, idle clocks) and calls these only when its rules allow.
pub trait Capture: Send {
    /// Picture size in pixels.
    fn size(&self) -> (u32, u32);
    /// What [`Capture::encode`] produces, e.g. `image/bmp`.
    fn codec(&self) -> &'static str;
    fn fps(&self) -> u32;
    /// Picture `frame` as palette indices into [`crate::live::palette_rgb`],
    /// row-major, top row first (screenshots for agents). Called only while
    /// the host allows capture.
    fn pixels(&self, frame: u64) -> Vec<u8>;
    /// Picture `frame` in true colour (packed RGB, row-major, top row
    /// first), for sources that have more colours than the palette (video
    /// and agent screenshots use it when given). None: use
    /// [`Capture::pixels`].
    fn rgb(&self, _frame: u64) -> Option<Vec<u8>> {
        None
    }
    /// Picture `frame`, encoded as [`Capture::codec`], for viewers.
    fn encode(&self, frame: u64) -> Vec<u8> {
        let (w, h) = self.size();
        crate::live::bmp8(w, h, &self.pixels(frame))
    }
    /// Input that the host has let through. Never called for a plugin
    /// without `live.input`.
    fn input(&mut self, events: &[LiveEvent]);
    /// Control was handed back (no person drives it now): drop any pointer
    /// state the picture shows.
    fn release(&mut self) {}
    /// A device action (`live.action`: home, open_url, …) with its value.
    /// Called only for a plugin with `live.devices`, while a person holds
    /// control. Ok(Some(png)): a screenshot to hand back. Err: a sentence
    /// saying why not.
    fn action(&mut self, _action: &str, _value: Option<&str>) -> Result<Option<Vec<u8>>, String> {
        Err("this source has no device actions".into())
    }
}

/// A source plugin's code.
pub trait LiveSource: Send {
    fn manifest(&self) -> &Manifest;
    /// What can be watched now.
    fn sources(&self) -> Vec<SourceInfo>;
    /// Start capturing `source` (an id from [`LiveSource::sources`]).
    fn open(&mut self, source: &str) -> Option<Box<dyn Capture>>;
    /// Why some or all of what this plugin shares cannot be offered here, a
    /// sentence each (e.g. a Wayland desktop without the portal). Shown in
    /// the picker; empty when everything is available.
    fn unavailable(&self) -> Vec<String> {
        vec![]
    }
    /// This source cannot take input even though the plugin can (e.g. an iOS
    /// Simulator through simctl): nobody may take control of it.
    fn view_only(&self, _source: &str) -> bool {
        false
    }
}

/// Application names and bundle ids that are tmuxedo itself: never offered,
/// never opened (a window of ours would show its own live view, codes and
/// tokens included).
pub const OWN_APPS: &[&str] = &["tmuxedo", "tmuxedo-runner"];
/// Bundle-id prefix of tmuxedo's own apps.
pub const OWN_BUNDLE_PREFIX: &str = "dev.tmuxedo.";

/// Is this one of tmuxedo's own windows (by app name, bundle id or pid)?
pub fn own_window(s: &SourceInfo, own_pid: u32) -> bool {
    s.pid == Some(own_pid)
        || s.app.as_deref().is_some_and(|a| {
            let a = a.trim().to_ascii_lowercase();
            OWN_APPS.contains(&a.as_str()) || a.starts_with(OWN_BUNDLE_PREFIX) || a == "dev.tmuxedo"
        })
}

/// A source plugin as the host runs it: its code plus what its manifest
/// lets it do.
pub struct Plugged {
    pub id: String,
    pub input: bool,
    pub devices: bool,
    kinds: Vec<String>,
    code: Box<dyn LiveSource>,
}

impl std::fmt::Debug for Plugged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plugged").field("id", &self.id).finish()
    }
}

impl Plugged {
    /// Admit `code` at `tier`: its manifest must be a live source that lints
    /// clean, and the tier must allow it (live sources are built in only in
    /// v1, plugins.md §9.1).
    pub fn new(code: Box<dyn LiveSource>, tier: &str) -> Result<Plugged, String> {
        let m = code.manifest();
        let mut problems = m.lint();
        if !m.is_live_source() {
            problems.insert(0, format!("{} is not a live source (kind = {:?})", m.id, m.kind()));
        }
        problems.extend(m.tier_refusals(tier));
        if !problems.is_empty() {
            return Err(format!("live source {}: {}", m.id, problems.join("; ")));
        }
        Ok(Plugged {
            id: m.id.clone(),
            input: m.has(LIVE_INPUT),
            devices: m.has(LIVE_DEVICES),
            kinds: m.live.as_ref().map(|l| l.kinds.clone()).unwrap_or_default(),
            code,
        })
    }

    /// Why the host will not offer `s` from this plugin, if it will not.
    pub fn refuse(&self, s: &SourceInfo, own_pid: u32) -> Option<&'static str> {
        if !wire::valid_source_id(&s.id) {
            return Some("invalid source id");
        }
        if !self.kinds.contains(&s.kind) {
            return Some("kind not declared in [live] kinds");
        }
        if !s.id.starts_with(&format!("{}:", s.kind)) {
            return Some("source id does not start with <kind>:");
        }
        if s.width == 0 || s.height == 0 {
            return Some("empty picture");
        }
        if own_window(s, own_pid) {
            return Some("one of tmuxedo's own windows");
        }
        None
    }

    /// The plugin's sources that the host offers.
    pub fn sources(&self) -> Vec<SourceInfo> {
        let me = std::process::id();
        self.code
            .sources()
            .into_iter()
            .filter(|s| self.refuse(s, me).is_none())
            .collect()
    }

    /// [`LiveSource::unavailable`].
    pub fn unavailable(&self) -> Vec<String> {
        self.code.unavailable()
    }

    /// `source` takes input: the plugin holds `live.input` and the source is
    /// not watch-only ([`LiveSource::view_only`]).
    pub fn takes_input(&self, source: &str) -> bool {
        self.input && !self.code.view_only(source)
    }
}

/// Every live source plugin the runner runs.
#[derive(Debug, Default)]
pub struct Sources {
    pub plugins: Vec<Plugged>,
}

/// A capture the host opened, with what its plugin may do.
pub struct Opened {
    pub plugin: String,
    pub input: bool,
    pub devices: bool,
    pub capture: Box<dyn Capture>,
}

impl Sources {
    /// The built-in sources `opts` turns on.
    pub fn builtin(opts: &crate::live::LiveOptions) -> Sources {
        let mut plugins = vec![];
        if opts.test_source {
            let code = builtin_code("test-pattern").expect("built in");
            plugins.push(Plugged::new(code, "builtin").expect("the test pattern is admitted"));
        }
        if opts.windows {
            let code = builtin_code(crate::live_window::PLUGIN_ID).expect("built in");
            plugins.push(Plugged::new(code, "builtin").expect("window share is admitted"));
        }
        if opts.devices {
            let code = builtin_code(crate::live_devices::PLUGIN_ID).expect("built in");
            plugins.push(Plugged::new(code, "builtin").expect("devices are admitted"));
        }
        Sources { plugins }
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// `(plugin, reason)` for what cannot be offered here.
    pub fn unavailable(&self) -> Vec<(String, String)> {
        self.plugins
            .iter()
            .flat_map(|p| p.unavailable().into_iter().map(|r| (p.id.clone(), r)))
            .collect()
    }

    /// `(plugin, source)` for every source on offer.
    pub fn list(&self) -> Vec<(&Plugged, SourceInfo)> {
        self.plugins
            .iter()
            .flat_map(|p| p.sources().into_iter().map(move |s| (p, s)))
            .collect()
    }

    /// Open `source`, only if it is on offer now (so a plugin cannot be made
    /// to capture a source the host filtered out).
    pub fn open(&mut self, source: &str) -> Option<Opened> {
        let p = self
            .plugins
            .iter_mut()
            .find(|p| p.sources().iter().any(|s| s.id == source))?;
        let capture = p.code.open(source)?;
        Some(Opened {
            plugin: p.id.clone(),
            input: p.input && !p.code.view_only(source),
            devices: p.devices,
            capture,
        })
    }
}

// ── the built-in test pattern ────────────────────────────────────────────

/// The built-in test-pattern source (`plugins/test-pattern`).
pub struct TestPattern {
    manifest: Manifest,
}

impl TestPattern {
    pub fn new() -> Self {
        Self {
            manifest: builtin_manifest("test-pattern"),
        }
    }
}

impl Default for TestPattern {
    fn default() -> Self {
        Self::new()
    }
}

/// A built-in live source's manifest (panics if it is not built in: a
/// programming error that `builtin_manifests_lint_clean` catches).
pub fn builtin_manifest(id: &str) -> Manifest {
    let files: Files = crate::plugin::builtin::live_package(id).expect("a built-in live source");
    Manifest::parse(&String::from_utf8_lossy(&files["plugin.toml"])).expect("its manifest parses")
}

impl LiveSource for TestPattern {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn sources(&self) -> Vec<SourceInfo> {
        use crate::live::{render_test, TEST_H, TEST_SOURCE, TEST_W, THUMB_H, THUMB_W};
        vec![SourceInfo {
            id: TEST_SOURCE.into(),
            kind: "test".into(),
            name: "Test pattern".into(),
            width: TEST_W,
            height: TEST_H,
            app: None,
            pid: None,
            thumbnail: Some(render_test(THUMB_W, THUMB_H, 0, &[], None)),
        }]
    }

    fn open(&mut self, source: &str) -> Option<Box<dyn Capture>> {
        (source == crate::live::TEST_SOURCE).then(|| Box::new(TestCapture::default()) as Box<dyn Capture>)
    }
}

/// One test-pattern stream: remembers pointer-downs (drawn as red dots) and
/// the pointer (a white cross).
#[derive(Default)]
pub struct TestCapture {
    dots: std::collections::VecDeque<(u32, u32)>,
    pointer: Option<(u32, u32)>,
}

impl Capture for TestCapture {
    fn size(&self) -> (u32, u32) {
        (crate::live::TEST_W, crate::live::TEST_H)
    }
    fn codec(&self) -> &'static str {
        "image/bmp"
    }
    fn fps(&self) -> u32 {
        crate::live::TEST_FPS
    }
    fn pixels(&self, frame: u64) -> Vec<u8> {
        let (w, h) = self.size();
        let dots: Vec<_> = self.dots.iter().copied().collect();
        crate::live::test_pixels(w, h, frame, &dots, self.pointer)
    }
    fn input(&mut self, events: &[LiveEvent]) {
        let (w, h) = self.size();
        for e in events {
            if let LiveEvent::Pointer { action, x, y, .. } = e {
                let at = wire::to_pixel(*x, *y, w, h);
                self.pointer = Some(at);
                if *action == PointerAction::Down {
                    if self.dots.len() == crate::live::MAX_DOTS {
                        self.dots.pop_front();
                    }
                    self.dots.push_back(at);
                }
            }
        }
    }
    /// Control was given back: no pointer cross any more.
    fn release(&mut self) {
        self.pointer = None;
    }
}

/// The code of the built-in live source `id` (for the conformance suite and
/// [`Sources::builtin`]).
pub fn builtin_code(id: &str) -> Option<Box<dyn LiveSource>> {
    match id {
        "test-pattern" => Some(Box::new(TestPattern::new())),
        crate::live_window::PLUGIN_ID => Some(Box::new(crate::live_window::WindowShare::from_env())),
        crate::live_devices::PLUGIN_ID => Some(Box::new(crate::live_devices::Devices::new(
            crate::live_devices::Tools::from_env(),
        ))),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fake source for host-rule tests: lists what it is told to, whatever
    /// the rules, and counts what reaches it.
    pub(crate) struct Fake {
        pub manifest: Manifest,
        pub list: Vec<SourceInfo>,
        pub inputs: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    pub(crate) fn fake_manifest(caps: &str, kinds: &str) -> Manifest {
        Manifest::parse(&format!(
            "schema = 1\nid = \"fake\"\nname = \"Fake\"\nversion = \"1.0.0\"\ncontract = \"1\"\n\
             kind = \"live-source\"\ncapabilities = [{caps}]\n[live]\nkinds = [{kinds}]\n"
        ))
        .unwrap()
    }

    pub(crate) fn info(id: &str, kind: &str) -> SourceInfo {
        SourceInfo {
            id: id.into(),
            kind: kind.into(),
            name: id.into(),
            width: 64,
            height: 32,
            app: None,
            pid: None,
            thumbnail: None,
        }
    }

    struct FakeCapture(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl Capture for FakeCapture {
        fn size(&self) -> (u32, u32) {
            (64, 32)
        }
        fn codec(&self) -> &'static str {
            "image/bmp"
        }
        fn fps(&self) -> u32 {
            5
        }
        fn pixels(&self, _: u64) -> Vec<u8> {
            vec![3; 64 * 32]
        }
        fn input(&mut self, events: &[LiveEvent]) {
            self.0.fetch_add(events.len(), std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl LiveSource for Fake {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
        fn sources(&self) -> Vec<SourceInfo> {
            self.list.clone()
        }
        fn open(&mut self, _: &str) -> Option<Box<dyn Capture>> {
            // Opens anything it is asked to: the host must not ask.
            Some(Box::new(FakeCapture(self.inputs.clone())))
        }
    }

    pub(crate) fn fake(caps: &str, kinds: &str, list: Vec<SourceInfo>) -> Fake {
        Fake {
            manifest: fake_manifest(caps, kinds),
            list,
            inputs: Default::default(),
        }
    }

    #[test]
    fn the_host_offers_only_declared_kinds_and_never_its_own_windows() {
        let me = std::process::id();
        let mut own_pid = info("window:1", "window");
        own_pid.pid = Some(me);
        let mut own_app = info("window:2", "window");
        own_app.app = Some("dev.tmuxedo.mac".into());
        let mut own_name = info("window:3", "window");
        own_name.app = Some("Tmuxedo".into());
        let mut other = info("window:4", "window");
        other.app = Some("Simulator".into());
        let list = vec![
            own_pid,
            own_app,
            own_name,
            other,
            info("simulator:A", "simulator"),
            info("x:5", "window"),
            info("window:bad id", "window"),
        ];
        let mut s = Sources {
            plugins: vec![Plugged::new(Box::new(fake("\"live.capture\"", "\"window\"", list)), "builtin").unwrap()],
        };
        let ids: Vec<_> = s.list().into_iter().map(|(_, i)| i.id).collect();
        assert_eq!(ids, ["window:4"]);
        assert!(s.open("window:4").is_some());
        for id in ["window:1", "window:2", "window:3", "simulator:A", "x:5", "window:9"] {
            assert!(s.open(id).is_none(), "{id}");
        }
    }

    #[test]
    fn plugged_admits_only_clean_built_in_live_sources() {
        let ok = Plugged::new(Box::new(fake("\"live.capture\"", "\"window\"", vec![])), "builtin").unwrap();
        assert!(!ok.input && !ok.devices);
        let e = Plugged::new(Box::new(fake("\"live.input\"", "\"window\"", vec![])), "builtin").unwrap_err();
        assert!(e.contains("needs capability live.capture"), "{e}");
        let e = Plugged::new(
            Box::new(fake("\"live.capture\", \"live.devices\"", "\"usb\"", vec![])),
            "local",
        )
        .unwrap_err();
        assert!(e.contains("live.devices is built-in only in v1"), "{e}");
        let mut agent = fake("\"live.capture\"", "\"window\"", vec![]);
        agent.manifest.kind = String::new();
        let e = Plugged::new(Box::new(agent), "builtin").unwrap_err();
        assert!(e.contains("is not a live source"), "{e}");
    }

    #[test]
    fn the_test_pattern_is_a_built_in_live_source() {
        let p = Plugged::new(Box::new(TestPattern::new()), "builtin").unwrap();
        assert!(p.input && !p.devices);
        assert_eq!(p.sources()[0].id, crate::live::TEST_SOURCE);
    }
}
