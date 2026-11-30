//! Dragging a divider with the mouse in the TUI (super::snap): the snap
//! targets over the TUI's one-cell separators, the cell floors, the hold,
//! and the drag from press to the one `layout.set_split_ratio` on release,
//! with Alt for a free drag and the watching refusal.

use super::app::{App, Out};
use super::snap::{self, Kind};
use super::view;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::Terminal;
use serde_json::{json, Value};
use tmuxedo_protocol::frames::Layout;

fn layout(v: Value) -> Layout {
    serde_json::from_value(v).unwrap()
}

fn two(ratio: f64) -> Value {
    json!({ "dir": "h", "ratio": ratio, "a": { "pane": "w1:p1" }, "b": { "pane": "w1:p2" } })
}

/// A machine with one tab holding `l`; `scope` "control" or "observe".
fn app(l: Value, size: (u16, u16), scope: &str) -> App {
    let mut ids = vec![];
    fn leaves(v: &Value, out: &mut Vec<String>) {
        match v["pane"].as_str() {
            Some(p) => out.push(p.to_string()),
            None => {
                leaves(&v["a"], out);
                leaves(&v["b"], out);
            }
        }
    }
    leaves(&l, &mut ids);
    let panes: Vec<Value> = ids
        .iter()
        .map(|id| json!({"id":id,"tabId":"w1:t1","cwd":"/work","command":"sh","title":"sh","cols":60,"rows":20}))
        .collect();
    let mut app = App::new(scope == "control", size);
    app.on_machines(&[json!({"id":"m1","name":"box","online":true})]);
    app.select_initial(None);
    app.on_text(
        "m1",
        &json!({"t":"welcome","sub":"u1","mid":"m1","scope":scope,"machine":{"online":true}}),
    );
    app.on_text(
        "m1",
        &json!({
            "t": "topology", "rev": 7,
            "workspaces": [{"id":"w1","name":"default","cwd":"/work","position":0}],
            "tabs": [{"id":"w1:t1","workspaceId":"w1","name":"main","position":0,"layout":l,"focusedPane":"w1:p1"}],
            "panes": panes,
        }),
    );
    app.out.clear();
    app
}

fn mouse(kind: MouseEventKind, x: u16, y: u16, alt: bool) -> MouseEvent {
    MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: if alt { KeyModifiers::ALT } else { KeyModifiers::NONE },
    }
}

fn down(x: u16, y: u16) -> MouseEvent {
    mouse(MouseEventKind::Down(MouseButton::Left), x, y, false)
}
fn drag(x: u16, y: u16, alt: bool) -> MouseEvent {
    mouse(MouseEventKind::Drag(MouseButton::Left), x, y, alt)
}
fn up(x: u16, y: u16, alt: bool) -> MouseEvent {
    mouse(MouseEventKind::Up(MouseButton::Left), x, y, alt)
}

fn reqs(app: &mut App) -> Vec<Value> {
    app.out
        .drain(..)
        .filter_map(|(_, o)| match o {
            Out::Text(v) if v["t"] == "req" => Some(v),
            _ => None,
        })
        .collect()
}

/// The shown tab's root split (screen cells).
fn root(app: &App) -> snap::Split {
    let main = view::areas(app.size).main;
    snap::splits(&app.tab().unwrap().layout, main).remove(0)
}

fn screen(app: &App) -> String {
    let mut t = Terminal::new(TestBackend::new(app.size.0, app.size.1)).unwrap();
    t.draw(|f| view::draw(app, f)).unwrap();
    let buf = t.backend().buffer().clone();
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn splits_match_what_the_view_draws() {
    let l = layout(json!({ "dir": "v", "ratio": 0.4, "a": two(0.3), "b": two(0.5) }));
    let area = Rect::new(10, 2, 121, 31);
    let mut panes = vec![];
    let mut seps = vec![];
    view::split_rects(&l, area, &mut panes, &mut seps);
    let s = snap::splits(&l, area);
    assert_eq!(s.iter().map(|s| s.sep).collect::<Vec<_>>(), seps);
    assert_eq!(s[0].path, Vec::<bool>::new());
    assert_eq!(s[1].path, vec![false]);
    assert_eq!(s[2].path, vec![true]);
    // The first half of each split is what the view gives its first pane.
    assert_eq!(s[1].at, panes[0].1.width);
    assert_eq!(s[0].at, panes[0].1.height);
    // A ratio sent back for `at` cells draws exactly `at` cells.
    for sp in &s {
        for c in 1..sp.size {
            let r = snap::ratio_for_cells(c, sp.size);
            if (snap::MIN_RATIO..=1.0 - snap::MIN_RATIO).contains(&(c as f64 / sp.size as f64)) {
                assert_eq!(snap::cells_for_ratio(r, sp.size), c, "{c} of {}", sp.size);
            }
        }
    }
}

#[test]
fn targets_are_the_fractions_even_and_80_columns_within_the_floor() {
    let l = layout(two(0.5));
    let main = Rect::new(0, 0, 121, 30);
    let s = snap::splits(&l, main).remove(0);
    assert_eq!((s.size, s.at), (120, 60));
    assert_eq!(snap::cell_range(&l, &s), (20, 100), "20 columns each side at least");
    let t = snap::targets(&l, main, &s);
    let got: Vec<(u16, &str)> = t.iter().map(|t| (t.at, t.label.as_str())).collect();
    assert_eq!(
        got,
        vec![
            (30, "¼"),
            (40, "⅓ · 80 cols"),
            (60, "½"),
            (80, "⅔ · 80 cols"),
            (90, "¾")
        ]
    );
    assert_eq!(t[2].kinds, vec![Kind::Fraction, Kind::Even]);
}

#[test]
fn a_nested_side_keeps_every_pane_above_the_floor() {
    // Left half holds two columns: it may not go under 20 + 1 + 20 cells.
    let l = layout(json!({ "dir": "h", "ratio": 0.5, "a": two(0.5), "b": { "pane": "w1:p3" } }));
    let main = Rect::new(0, 0, 121, 30);
    let s = snap::splits(&l, main).remove(0);
    let (lo, hi) = snap::cell_range(&l, &s);
    assert_eq!((lo, hi), (41, 100));
    let t = snap::targets(&l, main, &s);
    assert!(t.iter().all(|t| t.at >= 41 && t.at <= 100), "{t:?}");
    // Rows: 5 each side of a stacked split.
    let v = layout(json!({ "dir": "v", "ratio": 0.5, "a": { "pane": "w1:p1" }, "b": { "pane": "w1:p2" } }));
    let s = snap::splits(&v, Rect::new(0, 0, 80, 25)).remove(0);
    assert_eq!(snap::cell_range(&v, &s), (5, 19));
}

#[test]
fn a_divider_lines_up_with_another_one() {
    // Top row split at 30 %, bottom at 50 %: the bottom divider offers the top's position.
    let l = layout(json!({ "dir": "v", "ratio": 0.5, "a": two(0.3), "b": two(0.5) }));
    let main = Rect::new(0, 0, 121, 30);
    let all = snap::splits(&l, main);
    let (top, bottom) = (&all[1], &all[2]);
    let t = snap::targets(&l, main, bottom);
    let aligned = t
        .iter()
        .find(|t| t.kinds.contains(&Kind::Aligned))
        .expect("aligned target");
    assert_eq!(aligned.at, top.at);
    assert_eq!(aligned.at, 36);
    assert_eq!(aligned.label, "aligned");
}

#[test]
fn snapping_holds_one_cell_longer_and_ties_go_to_the_stronger_kind() {
    let l = layout(two(0.5));
    let main = Rect::new(0, 0, 121, 30);
    let s = snap::splits(&l, main).remove(0);
    let t = snap::targets(&l, main, &s);
    assert_eq!(snap::snap_to(41.5, &t, None).map(|t| t.at), Some(40));
    assert_eq!(snap::snap_to(43.0, &t, None).map(|t| t.at), None);
    assert_eq!(snap::snap_to(43.0, &t, Some(40)).map(|t| t.at), Some(40), "held");
    assert_eq!(snap::snap_to(44.0, &t, Some(40)).map(|t| t.at), None, "let go");
    let tie = vec![
        snap::Target {
            at: 10,
            kinds: vec![Kind::Cols],
            label: "80 cols".into(),
        },
        snap::Target {
            at: 12,
            kinds: vec![Kind::Aligned],
            label: "aligned".into(),
        },
    ];
    assert_eq!(snap::snap_to(11.0, &tie, None).map(|t| t.at), Some(12));
}

#[test]
fn dragging_the_divider_snaps_and_sends_one_ratio_on_release() {
    for size in [(140, 40), (100, 30), (90, 24)] {
        let mut a = app(two(0.5), size, "control");
        let s = root(&a);
        let y = s.sep.y + 2;
        a.on_mouse(down(s.sep.x, y));
        assert!(a.divider.is_some(), "{size:?}: the press holds the divider");
        assert!(reqs(&mut a).is_empty(), "nothing sent on press");
        // To a third of the tab, one cell off: it snaps to the third.
        let main = view::areas(a.size).main;
        let third = ((main.width - 1) as f64 / 3.0).round() as u16;
        a.on_mouse(drag(s.origin + third + 1, y, false));
        let d = a.divider.clone().unwrap();
        assert_eq!(d.at, third, "{size:?}");
        assert!(a.note.as_deref().unwrap().starts_with("⅓"), "{size:?}: {:?}", a.note);
        assert!(reqs(&mut a).is_empty(), "nothing sent while dragging");
        // The guide is drawn where it would land.
        let sc = screen(&a);
        let row: Vec<&str> = sc.lines().nth(y as usize).unwrap().split("").collect();
        assert_eq!(
            row.get(s.origin as usize + third as usize + 1).copied(),
            Some("┃"),
            "{size:?}\n{sc}"
        );
        a.on_mouse(up(s.origin + third + 1, y, false));
        assert!(a.divider.is_none());
        let r = reqs(&mut a);
        assert_eq!(r.len(), 1, "{r:#?}");
        assert_eq!(r[0]["method"], "layout.set_split_ratio");
        assert_eq!(r[0]["params"]["tab_id"], "w1:t1");
        assert_eq!(r[0]["params"]["path"], json!([]));
        let ratio = r[0]["params"]["ratio"].as_f64().unwrap();
        assert_eq!(
            snap::cells_for_ratio(ratio, s.size),
            third,
            "{size:?}: the runner draws exactly that"
        );
        a.on_text(
            "m1",
            &json!({"t":"res","id":r[0]["id"],"result":{"type":"layout_split_ratio_set"}}),
        );
        assert!(a.note.as_deref().unwrap().starts_with("Resized: ⅓"), "{:?}", a.note);
    }
}

#[test]
fn alt_drags_freely_and_the_floor_stops_it() {
    let mut a = app(two(0.5), (140, 40), "control");
    let s = root(&a);
    let y = s.sep.y + 1;
    a.on_mouse(down(s.sep.x, y));
    // With Alt, one cell off a third stays where the pointer is.
    let main = view::areas(a.size).main;
    let third = ((main.width - 1) as f64 / 3.0).round() as u16;
    a.on_mouse(drag(s.origin + third + 1, y, true));
    assert_eq!(a.divider.as_ref().unwrap().at, third + 1);
    assert!(a.divider.as_ref().unwrap().held.is_none());
    // Far left: stops at 20 columns and says so.
    a.on_mouse(drag(main.x, y, true));
    assert_eq!(a.divider.as_ref().unwrap().at, 20);
    assert!(a.note.as_deref().unwrap().contains("smallest"), "{:?}", a.note);
    a.on_mouse(up(main.x, y, true));
    let r = reqs(&mut a);
    assert_eq!(r.len(), 1);
    assert_eq!(
        snap::cells_for_ratio(r[0]["params"]["ratio"].as_f64().unwrap(), s.size),
        20
    );
}

#[test]
fn a_nested_divider_sends_its_path() {
    let l = json!({ "dir": "h", "ratio": 0.5, "a": { "pane": "w1:p1" }, "b": { "dir": "v", "ratio": 0.5, "a": { "pane": "w1:p2" }, "b": { "pane": "w1:p3" } } });
    let mut a = app(l, (140, 40), "control");
    let main = view::areas(a.size).main;
    let inner = snap::splits(&a.tab().unwrap().layout, main).remove(1);
    assert_eq!(inner.path, vec![true]);
    let x = inner.sep.x + 3;
    a.on_mouse(down(x, inner.sep.y));
    a.on_mouse(drag(x, inner.sep.y - 6, true));
    a.on_mouse(up(x, inner.sep.y - 6, true));
    let r = reqs(&mut a);
    assert_eq!(r.len(), 1, "{r:#?}");
    assert_eq!(r[0]["params"]["path"], json!([true]));
    assert_eq!(
        snap::cells_for_ratio(r[0]["params"]["ratio"].as_f64().unwrap(), inner.size),
        inner.at - 6
    );
}

#[test]
fn a_click_without_a_move_sends_nothing_and_panes_still_get_clicks() {
    let mut a = app(two(0.5), (140, 40), "control");
    let s = root(&a);
    a.on_mouse(down(s.sep.x, s.sep.y + 1));
    a.on_mouse(up(s.sep.x, s.sep.y + 1, false));
    assert!(reqs(&mut a).is_empty());
    assert!(a.divider.is_none());
    // A click inside the second pane focuses it, as before.
    a.on_mouse(down(s.sep.x + 5, s.sep.y + 1));
    assert!(a.divider.is_none());
    assert_eq!(a.focus.as_deref(), Some("w1:p2"));
}

#[test]
fn watching_says_how_to_resize_and_sends_nothing() {
    let mut a = app(two(0.5), (140, 40), "observe");
    let s = root(&a);
    a.on_mouse(down(s.sep.x, s.sep.y + 1));
    assert!(a.divider.is_none());
    assert_eq!(a.note.as_deref(), Some(snap::WATCHING));
    a.on_mouse(drag(s.sep.x - 30, s.sep.y + 1, false));
    a.on_mouse(up(s.sep.x - 30, s.sep.y + 1, false));
    assert!(reqs(&mut a).is_empty());
}

#[test]
fn a_refused_resize_says_so_in_words() {
    let mut a = app(two(0.5), (140, 40), "control");
    let s = root(&a);
    a.on_mouse(down(s.sep.x, s.sep.y + 1));
    a.on_mouse(up(s.sep.x - 30, s.sep.y + 1, true));
    let r = reqs(&mut a);
    a.on_text(
        "m1",
        &json!({"t":"res","id":r[0]["id"],"error":{"code":"split_not_found","message":"no"}}),
    );
    assert_eq!(
        a.note.as_deref(),
        Some("Could not resize that split. Nothing was changed.")
    );
}
