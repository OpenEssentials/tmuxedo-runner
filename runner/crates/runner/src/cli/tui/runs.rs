//! Team runs in the TUI (design agent-team-builder.md §5, multi-agent-workflows.md
//! §5.3): `run` frames kept per machine, and `prefix T`, a picker that shows each
//! run as a tree. `a`/`d` answer the item under the cursor (through the same
//! `needs.respond` as `prefix !`, and high risk stays for the web or the app),
//! `Enter` goes to a branch's pane. Teams themselves are read-only here.

use super::app::{App, Mode};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use serde_json::Value;
use std::collections::BTreeMap;
use tmuxedo_protocol::needs::NeedsYou;
use tmuxedo_protocol::runs::RunFrame;

/// One machine's runs, by id.
#[derive(Debug, Clone, Default)]
pub struct RunsState {
    pub runs: BTreeMap<String, RunFrame>,
}

impl RunsState {
    /// A frame from the machine's socket.
    pub fn observe(&mut self, v: &Value) {
        match v["t"].as_str() {
            Some("run") => {
                if let Ok(f) = serde_json::from_value::<RunFrame>(v.clone()) {
                    self.runs.insert(f.id.clone(), f);
                }
            }
            // The gateway replays what it keeps after welcome.
            Some("welcome") => self.runs.clear(),
            _ => {}
        }
    }

    /// Going first, then newest.
    pub fn ordered(&self) -> Vec<&RunFrame> {
        let mut v: Vec<&RunFrame> = self.runs.values().collect();
        v.sort_by_key(|r| {
            (
                !matches!(r.status.as_str(), "running" | "waiting"),
                std::cmp::Reverse(r.id.parse::<u64>().unwrap_or(0)),
            )
        });
        v
    }
}

/// One line of the picker.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub text: String,
    /// `Enter` goes here.
    pub pane: Option<String>,
    /// `a`/`d` answer this.
    pub item: Option<NeedsYou>,
}

fn glyph(status: &str) -> &'static str {
    match status {
        "done" => "✓",
        "failed" => "✗",
        "working" | "starting" | "running" => "●",
        "blocked" | "interrupted" | "waiting_person" => "■",
        _ => "○",
    }
}

fn run_glyph(status: &str) -> &'static str {
    if status == "waiting" {
        "■"
    } else {
        glyph(status)
    }
}

fn workflow_of(i: &NeedsYou) -> Option<(String, Option<String>, Option<u64>)> {
    let w = i.detail.as_ref()?.get("workflow")?;
    Some((
        w["runId"].as_str()?.to_string(),
        w["stepId"].as_str().map(str::to_string),
        w["index"].as_u64(),
    ))
}

/// The tree as lines: run, its steps, their branches, and what waits for you under
/// where it arose. An item the tree has no place for isn't here: `prefix !` has them all.
pub fn rows(state: &RunsState, items: &[NeedsYou]) -> Vec<Row> {
    let mut out = vec![];
    let item_row = |i: &NeedsYou, indent: &str| Row {
        text: format!("{indent}■ {}  [{}]", i.title, super::needs::keys_of(i)),
        pane: (!i.pane_id.is_empty()).then(|| i.pane_id.clone()),
        item: Some(i.clone()),
    };
    for r in state.ordered() {
        let done = r.nodes.iter().filter(|n| n.status == "done").count();
        out.push(Row {
            text: format!(
                "{} {} · run {} · {done} of {} steps",
                run_glyph(&r.status),
                r.name,
                r.id,
                r.nodes.len()
            ),
            pane: None,
            item: None,
        });
        for n in &r.nodes {
            let name = n.title.as_deref().unwrap_or(&n.step_id);
            let gate = if n.kind == "gate" { "◇ " } else { "" };
            out.push(Row {
                text: format!("  {} {gate}{name}", glyph(&n.status)),
                pane: None,
                item: None,
            });
            for i in items.iter().filter(|i| {
                workflow_of(i).is_some_and(|(run, step, index)| {
                    run == r.id && step.as_deref() == Some(&n.step_id) && index.is_none()
                })
            }) {
                out.push(item_row(i, "    "));
            }
            for b in &n.branches {
                let who = b.plugin.as_deref().unwrap_or("agent");
                let num = if n.branches.len() > 1 {
                    format!("#{} ", b.i)
                } else {
                    String::new()
                };
                out.push(Row {
                    text: format!("    {} {num}{who} · {}", glyph(&b.status), b.status),
                    pane: b.pane_id.clone(),
                    item: None,
                });
                let here = |i: &&NeedsYou| {
                    let by_pane = b
                        .pane_id
                        .as_deref()
                        .is_some_and(|p| !i.pane_id.is_empty() && p == i.pane_id);
                    let by_run = workflow_of(i).is_some_and(|(run, step, index)| {
                        run == r.id && step.as_deref() == Some(&n.step_id) && index == Some(u64::from(b.i))
                    });
                    by_pane || by_run
                };
                for i in items.iter().filter(here) {
                    out.push(item_row(i, "      "));
                }
            }
        }
    }
    out
}

impl App {
    fn runs_rows(&self) -> Vec<Row> {
        let Some(m) = self.machine() else { return vec![] };
        rows(&m.runs, &self.needs_items())
    }

    /// The picker's lines, for the view.
    pub fn runs_lines(&self) -> Vec<String> {
        self.runs_rows().into_iter().map(|r| r.text).collect()
    }

    /// `prefix T`.
    pub fn runs_open(&mut self) {
        if self.runs_rows().is_empty() {
            self.note = Some("No team runs on this machine yet. Start one with tmuxedo team run.".into());
            return;
        }
        self.mode = Mode::Runs(0);
    }

    /// A key in the picker.
    pub fn runs_key(&mut self, cursor: usize, k: KeyEvent) {
        let rows = self.runs_rows();
        if rows.is_empty() {
            self.mode = Mode::Normal;
            return;
        }
        let cursor = cursor.min(rows.len() - 1);
        self.mode = Mode::Runs(cursor);
        let row = &rows[cursor];
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Normal,
            KeyCode::Up => self.mode = Mode::Runs(cursor.saturating_sub(1)),
            KeyCode::Down => self.mode = Mode::Runs((cursor + 1).min(rows.len() - 1)),
            KeyCode::Enter => match &row.pane {
                Some(p) => {
                    let p = p.clone();
                    self.mode = Mode::Normal;
                    self.focus_pane_anywhere(&p);
                }
                None => self.note = Some("This line has no pane to go to.".into()),
            },
            KeyCode::Char(c @ ('a' | 'd')) => {
                let Some(it) = row.item.clone() else {
                    self.note = Some("Nothing to answer on this line.".into());
                    return;
                };
                let kind = if c == 'a' { "approve" } else { "deny" };
                match it.responses.iter().find(|r| r.kind == kind).map(|r| r.id.clone()) {
                    Some(_) if c == 'a' && it.risk == "high" => {
                        self.note = Some(
                            "High risk: approve it on the web or in the app (it asks you to confirm it’s you).".into(),
                        );
                    }
                    Some(id) => self.needs_send(&it, &id, None, None),
                    None => self.note = Some(format!("Nothing to {kind} here.")),
                }
            }
            _ => {}
        }
    }
}
