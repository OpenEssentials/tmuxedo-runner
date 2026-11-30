//! Snap to grid for the TUI's dividers (docs/design/pane-layouts.md §4, §8.5):
//! where a divider dragged with the mouse may stand and the positions it
//! snaps to. A port of `packages/layouts/src/snap.ts` over the TUI's own
//! geometry (`view::split_rects`): each split gives its two halves the cells
//! left after a one-cell separator, so a split's `size` here is its length
//! minus one and `at` is the first half's cells, exactly what `split_rects`
//! draws for `ratio = at / size`.
//!
//! The same targets as the web: in line with another divider, ¼ ⅓ ½ ⅔ ¾ of
//! the tab, even, and 80/120 columns for a single column of panes; within 2
//! cells, kept for one more cell once snapped; never a pane under 20x5 along
//! the dragged axis.

use super::app::{App, Mode};
use super::view;
use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use serde_json::json;
use tmuxedo_protocol::frames::{Layout, SplitDir};

/// The fractions of the whole tab a divider snaps to: no fifths or sixths.
pub const SNAP_FRACTIONS: [(f64, &str); 5] = [(0.25, "¼"), (1.0 / 3.0, "⅓"), (0.5, "½"), (2.0 / 3.0, "⅔"), (0.75, "¾")];
/// The widths terminal programs are written for.
pub const SNAP_COLUMNS: [u16; 2] = [80, 120];
/// Snaps within this many cells of a target.
pub const SNAP_RADIUS: f64 = 2.0;
/// Once snapped, kept until this many cells further out.
pub const SNAP_HYSTERESIS: f64 = 1.0;
/// No pane goes under this many columns, rows along the dragged axis.
pub const FLOOR: (u16, u16) = (20, 5);
/// A split's ratio stays within this of either end (the runner's `MIN_RATIO`).
pub const MIN_RATIO: f64 = 0.05;

/// In order of strength: the stronger kind wins a tie and names the snap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Aligned,
    Fraction,
    Even,
    Cols,
}

/// One position a divider snaps to.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    /// Cells of the split's first half.
    pub at: u16,
    /// Every reason, strongest first.
    pub kinds: Vec<Kind>,
    /// What the status line calls it: "⅓", "aligned", "even", "80 cols", "½ · aligned".
    pub label: String,
}

/// One split of the tree, placed in the TUI's cells.
#[derive(Debug, Clone, PartialEq)]
pub struct Split {
    pub path: Vec<bool>,
    pub dir: SplitDir,
    /// The cells the split divides (both halves and the separator).
    pub rect: Rect,
    /// The separator's cells.
    pub sep: Rect,
    /// Cells shared by the two halves (the length less the separator).
    pub size: u16,
    /// Where the first half starts along the axis (screen cells).
    pub origin: u16,
    /// Cells of the first half now.
    pub at: u16,
}

fn along(dir: SplitDir, r: Rect) -> (u16, u16) {
    if dir == SplitDir::H {
        (r.x, r.width)
    } else {
        (r.y, r.height)
    }
}

/// The cells a first half gets from `ratio` of `size`: `view::split_rects`' rounding.
pub fn cells_for_ratio(ratio: f64, size: u16) -> u16 {
    if size < 2 {
        return size;
    }
    ((size as f64) * ratio).round().clamp(1.0, (size - 1) as f64) as u16
}

/// The ratio that gives a first half exactly `cells` of `size`, within the runner's limits.
pub fn ratio_for_cells(cells: u16, size: u16) -> f64 {
    if size == 0 {
        return 0.5;
    }
    (cells as f64 / size as f64).clamp(MIN_RATIO, 1.0 - MIN_RATIO)
}

/// Every split with its cells, parents before children, first half before second.
pub fn splits(l: &Layout, area: Rect) -> Vec<Split> {
    fn walk(l: &Layout, r: Rect, path: Vec<bool>, out: &mut Vec<Split>) {
        let Layout::Split { dir, ratio, a, b } = l else { return };
        let (origin, len) = along(*dir, r);
        let size = len.saturating_sub(1);
        let at = cells_for_ratio(*ratio, size);
        let (ra, sep, rb) = if *dir == SplitDir::H {
            (
                Rect::new(r.x, r.y, at, r.height),
                Rect::new(r.x + at, r.y, len.min(1), r.height),
                Rect::new(r.x + at + 1, r.y, size - at, r.height),
            )
        } else {
            (
                Rect::new(r.x, r.y, r.width, at),
                Rect::new(r.x, r.y + at, r.width, len.min(1)),
                Rect::new(r.x, r.y + at + 1, r.width, size - at),
            )
        };
        out.push(Split {
            path: path.clone(),
            dir: *dir,
            rect: r,
            sep,
            size,
            origin,
            at,
        });
        let mut pa = path.clone();
        pa.push(false);
        walk(a, ra, pa, out);
        let mut pb = path;
        pb.push(true);
        walk(b, rb, pb, out);
    }
    let mut out = vec![];
    walk(l, area, vec![], &mut out);
    out
}

fn node_at<'a>(l: &'a Layout, path: &[bool]) -> Option<&'a Layout> {
    let mut n = l;
    for &second in path {
        match n {
            Layout::Split { a, b, .. } => n = if second { b } else { a },
            Layout::Pane { .. } => return None,
        }
    }
    Some(n)
}

/// The split whose separator holds the cell (x, y).
pub fn split_under(l: &Layout, area: Rect, x: u16, y: u16) -> Option<Split> {
    splits(l, area)
        .into_iter()
        .find(|s| x >= s.sep.x && x < s.sep.right() && y >= s.sep.y && y < s.sep.bottom())
}

/// The fewest and the most cells the first half may have: no pane on either
/// side under the floor along this axis, the ratio within the runner's
/// limits. When the split is already tighter than that, only the ratio
/// limits hold, so the divider can still be moved to make room.
pub fn cell_range(l: &Layout, s: &Split) -> (u16, u16) {
    let Some(Layout::Split { a, b, .. }) = node_at(l, &s.path) else {
        return (s.at, s.at);
    };
    if s.size < 2 {
        return (s.at, s.at);
    }
    let h = s.dir == SplitDir::H;
    let need = if h { FLOOR.0 } else { FLOOR.1 };
    let roomy = |side: &Layout, cells: u16| {
        let r = if h {
            Rect::new(0, 0, cells, s.rect.height)
        } else {
            Rect::new(0, 0, s.rect.width, cells)
        };
        let mut panes = vec![];
        view::split_rects(side, r, &mut panes, &mut vec![]);
        panes.iter().all(|(_, r)| along(s.dir, *r).1 >= need)
    };
    let in_ratio = |c: u16| {
        let f = c as f64 / s.size as f64;
        (MIN_RATIO - 1e-9..=1.0 - MIN_RATIO + 1e-9).contains(&f)
    };
    let ok = |c: i32, strict: bool| {
        c >= 1
            && c < s.size as i32
            && in_ratio(c as u16)
            && (!strict || (roomy(a, c as u16) && roomy(b, s.size - c as u16)))
    };
    let at = s.at as i32;
    let strict = ok(at, true);
    let (mut lo, mut hi) = (at, at);
    if !strict && !ok(at, false) {
        let near = (1..s.size as i32)
            .filter(|c| ok(*c, false))
            .min_by_key(|c| (c - at).abs());
        let Some(near) = near else { return (s.at, s.at) };
        (lo, hi) = (near, near);
    }
    while ok(lo - 1, strict) {
        lo -= 1;
    }
    while ok(hi + 1, strict) {
        hi += 1;
    }
    (lo as u16, hi as u16)
}

/// How many panes share `dir` in a row (or a column) of this subtree.
fn run(n: &Layout, dir: SplitDir) -> u16 {
    match n {
        Layout::Split { dir: d, a, b, .. } if *d == dir => run(a, dir) + run(b, dir),
        _ => 1,
    }
}

/// Where the divider of `s` snaps, sorted by position, each position once.
/// `main` is the whole tab's area (the fractions are of it).
pub fn targets(l: &Layout, main: Rect, s: &Split) -> Vec<Target> {
    let Some(Layout::Split { a, b, .. }) = node_at(l, &s.path) else {
        return vec![];
    };
    let (lo, hi) = cell_range(l, s);
    let mut found: Vec<(u16, Kind, String)> = vec![];
    let mut add = |at: i32, kind: Kind, label: String| {
        if at >= lo as i32 && at <= hi as i32 {
            found.push((at as u16, kind, label));
        }
    };
    let under = |p: &[bool]| p.len() >= s.path.len() && p[..s.path.len()] == s.path[..];
    for o in splits(l, main) {
        if o.dir != s.dir || under(&o.path) {
            continue;
        }
        add(
            o.origin as i32 + o.at as i32 - s.origin as i32,
            Kind::Aligned,
            "aligned".into(),
        );
    }
    let (base, len) = along(s.dir, main);
    let total = len.saturating_sub(1) as f64;
    for (f, label) in SNAP_FRACTIONS {
        add(
            (total * f).round() as i32 - (s.origin as i32 - base as i32),
            Kind::Fraction,
            label.into(),
        );
    }
    let (na, nb) = (run(a, s.dir), run(b, s.dir));
    add(
        cells_for_ratio(na as f64 / (na + nb) as f64, s.size) as i32,
        Kind::Even,
        "even".into(),
    );
    if s.dir == SplitDir::H {
        for c in SNAP_COLUMNS {
            if na == 1 {
                add(c as i32, Kind::Cols, format!("{c} cols"));
            }
            if nb == 1 {
                add(s.size as i32 - c as i32, Kind::Cols, format!("{c} cols"));
            }
        }
    }
    found.sort_by_key(|(at, kind, _)| (*at, *kind));
    let mut out: Vec<Target> = vec![];
    let mut names: Vec<Vec<(Kind, String)>> = vec![];
    for (at, kind, label) in found {
        if out.last().map(|t| t.at) != Some(at) {
            out.push(Target {
                at,
                kinds: vec![],
                label: String::new(),
            });
            names.push(vec![]);
        }
        let t = out.last_mut().unwrap();
        if !t.kinds.contains(&kind) {
            t.kinds.push(kind);
            names.last_mut().unwrap().push((kind, label));
        }
    }
    for (t, n) in out.iter_mut().zip(names) {
        // A fraction is named first (it says where), and "even" adds nothing to it.
        let fraction = n.iter().find(|(k, _)| *k == Kind::Fraction).cloned();
        let mut shown: Vec<String> = fraction.iter().map(|(_, l)| l.clone()).collect();
        shown.extend(
            n.iter()
                .filter(|(k, _)| *k != Kind::Fraction && !(fraction.is_some() && *k == Kind::Even))
                .map(|(_, l)| l.clone()),
        );
        shown.truncate(2);
        t.label = shown.join(" · ");
    }
    out
}

/// The target a divider dragged to `raw` cells snaps to, or None: the nearest
/// within the radius, at equal distance the stronger kind. `held` is the one it
/// is on: kept until one cell further out.
pub fn snap_to(raw: f64, targets: &[Target], held: Option<u16>) -> Option<&Target> {
    if let Some(kept) = held.and_then(|h| targets.iter().find(|t| t.at == h)) {
        if (raw - kept.at as f64).abs() <= SNAP_RADIUS + SNAP_HYSTERESIS {
            return Some(kept);
        }
    }
    let mut best: Option<&Target> = None;
    for t in targets {
        let d = (raw - t.at as f64).abs();
        if d > SNAP_RADIUS {
            continue;
        }
        best = match best {
            None => Some(t),
            Some(b) => {
                let bd = (raw - b.at as f64).abs();
                if d < bd || (d == bd && t.kinds[0] < b.kinds[0]) {
                    Some(t)
                } else {
                    Some(b)
                }
            }
        };
    }
    best
}

/// A divider being dragged with the mouse.
#[derive(Debug, Clone, PartialEq)]
pub struct Drag {
    pub mid: String,
    pub tab: String,
    pub path: Vec<bool>,
    pub dir: SplitDir,
    /// Cells of the first half when the drag started, and now.
    pub start: u16,
    pub at: u16,
    /// The target it is on, if any (its label).
    pub held: Option<(u16, String)>,
    /// At the smallest (-1) or largest (1) end of its range.
    pub edge: i8,
}

impl Drag {
    /// Where the pointer is now (screen cell along the split's axis), `free` with Alt held.
    pub fn moved(&mut self, l: &Layout, main: Rect, pos: u16, free: bool) {
        let Some(s) = splits(l, main).into_iter().find(|s| s.path == self.path) else {
            return;
        };
        let (lo, hi) = cell_range(l, &s);
        let raw = pos as f64 - s.origin as f64;
        let held = self.held.as_ref().map(|h| h.0);
        let ts = if free { vec![] } else { targets(l, main, &s) };
        let (at, held) = match snap_to(raw, &ts, held) {
            Some(t) => (t.at, Some((t.at, t.label.clone()))),
            None => ((raw.round().max(0.0) as u16).clamp(lo, hi), None),
        };
        self.at = at;
        self.held = held;
        self.edge = if at <= lo && raw < lo as f64 {
            -1
        } else if at >= hi && raw > hi as f64 {
            1
        } else {
            0
        };
    }

    /// What the status line says while dragging: "⅓ · 61 | 122 cols", "smallest".
    pub fn bubble(&self, size: u16) -> String {
        let unit = if self.dir == SplitDir::H { "cols" } else { "rows" };
        let mut s = format!("{} | {} {unit}", self.at, size.saturating_sub(self.at));
        if let Some((_, l)) = &self.held {
            s = format!("{l} · {s}");
        }
        match self.edge {
            -1 => s.push_str(" · smallest"),
            1 => s.push_str(" · largest"),
            _ => {}
        }
        s
    }
}

/// What a drag on a divider says without control.
pub const WATCHING: &str = "You are watching. Take control to resize splits.";

impl App {
    /// A left press at (x, y): on a divider of the shown tab, start dragging it
    /// (or say why not). False when it is not on a divider.
    pub(super) fn divider_press(&mut self, x: u16, y: u16) -> bool {
        if self.mode != Mode::Normal || self.chat.is_some() || self.zoomed_pane().is_some() {
            return false;
        }
        let main = view::areas(self.size).main;
        let (Some(tab), Some(mid)) = (self.tab(), self.machine().map(|m| m.id.clone())) else {
            return false;
        };
        let Some(s) = split_under(&tab.layout, main, x, y) else {
            return false;
        };
        let tab = tab.id.clone();
        if !self.machine().is_some_and(|m| m.online) {
            self.note = Some("The machine is not connected.".into());
            return true;
        }
        if !self.can_control() {
            self.note = Some(WATCHING.into());
            return true;
        }
        self.selection = None;
        self.divider = Some(Drag {
            mid,
            tab,
            path: s.path,
            dir: s.dir,
            start: s.at,
            at: s.at,
            held: None,
            edge: 0,
        });
        self.divider_bubble();
        true
    }

    /// A drag or release while a divider is held: snap as it moves, send one
    /// `layout.set_split_ratio` on release when it moved.
    pub(super) fn divider_mouse(&mut self, m: MouseEvent) {
        let Some(mut d) = self.divider.clone() else { return };
        let main = view::areas(self.size).main;
        // The tab went away or changed machine under the drag: drop it, send nothing.
        let layout = match (self.machine(), self.tab()) {
            (Some(mc), Some(t)) if mc.id == d.mid && t.id == d.tab => t.layout.clone(),
            _ => {
                self.divider = None;
                return;
            }
        };
        let pos = if d.dir == SplitDir::H { m.column } else { m.row };
        let free = m.modifiers.contains(KeyModifiers::ALT);
        match m.kind {
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Down(MouseButton::Left) => {
                d.moved(&layout, main, pos, free);
                self.divider = Some(d);
                self.divider_bubble();
            }
            MouseEventKind::Up(_) => {
                d.moved(&layout, main, pos, free);
                self.divider = None;
                let Some(s) = splits(&layout, main).into_iter().find(|s| s.path == d.path) else {
                    return;
                };
                if d.at == s.at {
                    self.note = None;
                    return;
                }
                let what = d.bubble(s.size);
                let params = json!({ "tab_id": d.tab, "path": d.path, "ratio": ratio_for_cells(d.at, s.size) });
                self.request_layout(
                    "layout.set_split_ratio",
                    params,
                    super::arrange_ui::LayoutReq::Ratio(what),
                );
            }
            _ => {}
        }
    }

    fn divider_bubble(&mut self) {
        let Some(d) = &self.divider else { return };
        let main = view::areas(self.size).main;
        let size = self
            .tab()
            .and_then(|t| splits(&t.layout, main).into_iter().find(|s| s.path == d.path))
            .map_or(0, |s| s.size);
        self.note = Some(format!("{} · Alt drags freely", d.bubble(size)));
    }

    /// Where the dragged divider is drawn now (its cells on screen), if one is held.
    pub fn divider_guide(&self) -> Option<Rect> {
        let d = self.divider.as_ref()?;
        let t = self.tab().filter(|t| t.id == d.tab)?;
        let s = splits(&t.layout, view::areas(self.size).main)
            .into_iter()
            .find(|s| s.path == d.path)?;
        let shift = d.at as i32 - s.at as i32;
        Some(if d.dir == SplitDir::H {
            Rect {
                x: (s.sep.x as i32 + shift) as u16,
                ..s.sep
            }
        } else {
            Rect {
                y: (s.sep.y as i32 + shift) as u16,
                ..s.sep
            }
        })
    }
}
