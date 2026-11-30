//! The run picker (super::runs): `run` frames from the shared fixture, the tree on
//! screen, `Enter` to a branch's pane, an answer as `req needs.respond`, high risk
//! kept for the web, and a machine with no runs saying so.

use super::app::{App, Mode, Out};
use super::runs::{rows, RunsState};
use super::view;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use serde_json::{json, Value};

fn fx() -> Value {
    let p = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../packages/protocol/fixtures/workflow-run.json"
    );
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn topology() -> Value {
    let pane = |id: &str| json!({"id":id,"tabId":"w3:t1","cwd":"/","command":"claude","title":format!("t-{id}"),"cols":80,"rows":24,"workflow":{"runId":"12","stepId":"build","index":1}});
    json!({
        "t": "topology", "rev": 1,
        "workspaces": [{"id":"w3","name":"default","cwd":"/","position":0}],
        "tabs": [{"id":"w3:t1","workspaceId":"w3","name":"main","position":0,"layout":{"pane":"w3:p7"}}],
        "panes": [pane("w3:p7")]
    })
}

fn gate(risk: &str) -> Value {
    json!({
        "id": "wf-12-ship", "paneId": "", "plugin": "tmuxedo", "kind": "review", "title": "Ship?",
        "detail": {"workflow": {"runId": "12", "stepId": "ship", "name": "Fan"}},
        "risk": risk,
        "responses": [
            {"id": "approve", "kind": "approve", "label": "Approve", "requires": "stepup"},
            {"id": "deny", "kind": "deny", "label": "Deny", "requires": "stepup"}
        ],
        "answerVia": "action", "source": "core", "createdAt": "2026-11-03T14:10:00.000Z"
    })
}

fn app(risk: &str) -> App {
    let mut a = App::new(true, (120, 20));
    a.on_machines(&[json!({"id":"m1","name":"box","online":true})]);
    a.select_initial(None);
    a.on_text("m1", &json!({"t":"welcome","sub":"u1","mid":"m1","scope":"control","machine":{"online":true,"hello":{"v":1,"runner":{"features":["needs","runs"]}}}}));
    a.on_text("m1", &topology());
    a.on_text("m1", &fx()["frames"]["valid"]["at_a_gate"]);
    a.on_text("m1", &json!({"t":"needs","paneId":"","items":[gate(risk)]}));
    a
}

fn sent(a: &mut App) -> Vec<Value> {
    a.out
        .drain(..)
        .filter_map(|(_, o)| match o {
            Out::Text(v) => Some(v),
            Out::Data(_) => None,
        })
        .collect()
}

fn key(c: KeyCode) -> KeyEvent {
    KeyEvent::new(c, KeyModifiers::NONE)
}

fn prefixed(a: &mut App, c: KeyCode) {
    a.on_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
    a.on_key(key(c));
}

fn screen(a: &App) -> String {
    let mut t = Terminal::new(TestBackend::new(120, 20)).unwrap();
    t.draw(|f| view::draw(a, f)).unwrap();
    let b = t.backend().buffer();
    (0..b.area.height)
        .map(|y| {
            (0..b.area.width)
                .map(|x| b[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn prefix_t_shows_the_run_as_a_tree() {
    let mut a = app("normal");
    prefixed(&mut a, KeyCode::Char('T'));
    assert_eq!(a.mode, Mode::Runs(0));
    let s = screen(&a);
    assert!(s.contains("Fan-out then judge · run 12 · 1 of 2 steps"), "{s}");
    assert!(s.contains("Build it"), "{s}");
    assert!(s.contains("#1 claude"), "{s}");
    assert!(s.contains("#2 codex"), "{s}");
    assert!(s.contains("◇ Ship?"), "{s}");
    assert!(s.contains("a approve"), "{s}");
}

#[test]
fn enter_goes_to_a_branchs_pane_and_a_line_without_one_says_so() {
    let mut a = app("normal");
    a.mode = Mode::Runs(0);
    a.on_key(key(KeyCode::Enter));
    assert_eq!(a.note.as_deref(), Some("This line has no pane to go to."));
    a.mode = Mode::Runs(2);
    a.on_key(key(KeyCode::Enter));
    assert_eq!(a.mode, Mode::Normal);
}

fn gate_row(a: &App) -> usize {
    a.runs_lines()
        .iter()
        .position(|l| l.contains("■ Ship?  ["))
        .expect("the gate's item")
}

#[test]
fn a_and_d_answer_the_item_under_the_cursor() {
    let mut a = app("normal");
    a.mode = Mode::Runs(gate_row(&a));
    a.on_key(key(KeyCode::Char('d')));
    let frame = sent(&mut a)
        .into_iter()
        .find(|v| v["method"] == "needs.respond")
        .expect("a needs.respond");
    assert_eq!(frame["params"]["itemId"], "wf-12-ship");
    assert_eq!(frame["params"]["responseId"], "deny");
}

#[test]
fn a_line_with_nothing_to_answer_says_so() {
    let mut a = app("normal");
    a.mode = Mode::Runs(0);
    a.on_key(key(KeyCode::Char('a')));
    assert_eq!(a.note.as_deref(), Some("Nothing to answer on this line."));
}

#[test]
fn high_risk_stays_for_the_web_or_the_app() {
    let mut a = app("high");
    a.mode = Mode::Runs(gate_row(&a));
    a.on_key(key(KeyCode::Char('a')));
    assert!(a.note.as_deref().unwrap_or("").starts_with("High risk"));
    assert!(!sent(&mut a).iter().any(|v| v["method"] == "needs.respond"));
}

#[test]
fn no_runs_says_so_and_a_later_frame_replaces_the_run() {
    let mut a = App::new(true, (120, 20));
    a.on_machines(&[json!({"id":"m1","name":"box","online":true})]);
    a.select_initial(None);
    prefixed(&mut a, KeyCode::Char('T'));
    assert_eq!(a.mode, Mode::Normal);
    assert!(a.note.as_deref().unwrap_or("").contains("No team runs"));

    let mut s = RunsState::default();
    let mut f = fx()["frames"]["valid"]["at_a_gate"].clone();
    s.observe(&f);
    f["status"] = json!("done");
    s.observe(&f);
    assert_eq!(s.runs.len(), 1);
    assert_eq!(s.runs["12"].status, "done");
    s.observe(&json!({"t":"run","id":"bad"}));
    assert_eq!(s.runs.len(), 1, "junk changes nothing");
    assert!(!rows(&s, &[]).is_empty());
    s.observe(&json!({"t":"welcome"}));
    assert!(s.runs.is_empty());
}
