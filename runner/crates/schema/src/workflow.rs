//! Workflow files: what a team is on disk (docs/design/agent-team-builder.md
//! §2.3, docs/design/multi-agent-workflows.md §4.2) and the one normal form
//! of it. A team is a workflow; the two words name the same document.
//!
//! [`parse`] reads the TOML text. Unlike a role, a workflow file keeps what it
//! does not understand: an unknown key is listed in [`Parsed::unknown`] and
//! never refused, so the editors can show it as "fields the canvas doesn't
//! edit" and leave it alone. A known key with a wrong value is refused, with
//! the path of the field and a sentence saying what it should be.
//!
//! The checks that need roles and plugins are in [`crate::workflow_check`],
//! the format-preserving edits in [`crate::workflow_edit`].
//!
//! Everything in a workflow is text a person (or a repository) wrote.

use std::collections::BTreeMap;
use std::ops::Range;

use serde_json::{json, Map, Number, Value};
use tmuxedo_protocol::roles::role_id_ok;
use toml_edit::{ImDocument, Item};

/// The only `schema` a workflow may name; a file without one is schema 1.
pub const WORKFLOW_SCHEMA: u64 = 1;
/// The text of one file, in bytes.
pub const MAX_WORKFLOW_BYTES: usize = 256 * 1024;
/// Steps of one workflow.
pub const MAX_STEPS: usize = 64;
/// Inputs of one workflow.
pub const MAX_INPUTS: usize = 32;
/// Branches of one step (the canvas stepper's ×8).
pub const MAX_FANOUT: u64 = 8;
/// `subagents` of one step (a role's own limit on `delegates`).
pub const MAX_SUBAGENTS: usize = tmuxedo_protocol::roles::ROLE_DELEGATES_MAX;
/// `agent.args` of one step.
pub const MAX_ARGS: usize = 32;
pub const MAX_ARG_CHARS: usize = 1024;
/// `name` of a workflow.
pub const MAX_NAME_CHARS: usize = 80;
/// `title` of a step.
pub const MAX_TITLE_CHARS: usize = 200;
/// `prompt` of a step, in UTF-8 bytes (a role's own limit on instructions).
pub const MAX_PROMPT_BYTES: usize = tmuxedo_protocol::roles::ROLE_INSTRUCTIONS_MAX_BYTES;
/// `worktree`, `done_when` and the like.
pub const MAX_LINE_CHARS: usize = 256;

/// What `needs_you` may say on a gate.
pub const GATE_NEEDS: &[&str] = &["approve", "reply", "choose"];
/// What `needs_you` may say on an agent step: raise an item when done, and go on.
pub const STEP_NEEDS: &[&str] = &["review"];
/// What `stop_on` may name.
pub const STOP_ON: &[&str] = &["failed", "limit"];
/// What an input's `type` may say.
pub const INPUT_TYPES: &[&str] = &["text", "int"];

const TOP_KEYS: &[&str] = &[
    "schema",
    "name",
    "description",
    "inputs",
    "stop_on",
    "spend_cap_usd",
    "step",
    "layout",
];
/// The most a team's `spend_cap_usd` may be (US dollars).
pub const MAX_SPEND_CAP_USD: f64 = 100_000.0;
const INPUT_KEYS: &[&str] = &["type", "default"];
const STEP_KEYS: &[&str] = &[
    "id",
    "kind",
    "role",
    "agent",
    "fanout",
    "alternate",
    "worktree",
    "prompt",
    "subagents",
    "after",
    "needs_you",
    "title",
    "done_when",
    "stop_on",
];
const AGENT_KEYS: &[&str] = &["plugin", "args"];
/// What a gate has no use for: it starts no agent.
const NOT_ON_A_GATE: &[&str] = &[
    "role",
    "agent",
    "fanout",
    "alternate",
    "worktree",
    "prompt",
    "subagents",
    "done_when",
];

/// How much a problem matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// The team cannot run like this.
    Error,
    /// Nothing is wrong with it, but a person has to approve it first.
    BlocksRun,
    /// It can run, but not the way it reads, or it may not fit.
    Warning,
    /// Worth knowing; nothing to fix.
    Info,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
            Severity::BlocksRun => "blocks_run",
        }
    }
}

/// One thing to say about a workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowProblem {
    pub severity: Severity,
    /// What, as a stable word clients can switch on.
    pub code: &'static str,
    /// The field, dotted (`step.0.subagents.1`); empty for the document.
    pub path: String,
    /// The 1-based line in the text, when the problem has one.
    pub line: Option<u32>,
    /// What, for a person: a plain sentence that says what to do about it.
    pub message: String,
    /// The step it is about.
    pub step: Option<String>,
    /// The 1-based branch it is about, when only some branches are affected.
    pub branch: Option<u32>,
    /// The steps to highlight (a loop in `after`).
    pub steps: Vec<String>,
    /// Stable words for the fixes a client may offer (`make_step`, ...).
    pub fixes: Vec<String>,
    /// The helper role it is about: a role's own helpers have no field of their own to name it by.
    pub helper: Option<String>,
}

impl WorkflowProblem {
    pub fn new(severity: Severity, code: &'static str, path: impl Into<String>, message: impl Into<String>) -> Self {
        WorkflowProblem {
            severity,
            code,
            path: path.into(),
            line: None,
            message: message.into(),
            step: None,
            branch: None,
            steps: Vec::new(),
            fixes: Vec::new(),
            helper: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "severity": self.severity.as_str(),
            "code": self.code,
            "path": self.path,
            "message": self.message,
            "fixes": self.fixes,
        });
        if let Some(line) = self.line {
            out["line"] = json!(line);
        }
        if let Some(step) = &self.step {
            out["step"] = json!(step);
        }
        if let Some(branch) = self.branch {
            out["branch"] = json!(branch);
        }
        if !self.steps.is_empty() {
            out["steps"] = json!(self.steps);
        }
        if let Some(helper) = &self.helper {
            out["helper"] = json!(helper);
        }
        out
    }
}

/// `kind` of a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Agent,
    Gate,
}

/// `fanout` of a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fanout {
    Count(u64),
    /// `"{inputs.<name>}"`: known when the run starts.
    Input(String),
}

/// `role` of a step: `id`, or `id@version` to pin one version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRef {
    pub id: String,
    pub version: Option<u64>,
}

/// `agent` of a step: an ad-hoc agent, or the CLI for a role that runs on any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSpec {
    pub plugin: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    /// One of [`INPUT_TYPES`].
    pub kind: String,
    pub default: Option<Value>,
}

/// One `[[step]]` in normal form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub id: String,
    pub kind: StepKind,
    pub role: Option<RoleRef>,
    pub agent: Option<AgentSpec>,
    pub fanout: Option<Fanout>,
    pub alternate: Vec<String>,
    pub worktree: Option<String>,
    pub prompt: Option<String>,
    /// Role ids it may call in-process; `None` = the role's `delegates`.
    pub subagents: Option<Vec<String>>,
    /// Always a list, however the file wrote it.
    pub after: Vec<String>,
    pub needs_you: Option<String>,
    pub title: Option<String>,
    pub done_when: Option<String>,
    pub stop_on: Vec<String>,
}

/// A workflow in normal form.
#[derive(Debug, Clone, PartialEq)]
pub struct Workflow {
    pub name: String,
    pub description: Option<String>,
    pub inputs: BTreeMap<String, Input>,
    pub stop_on: Vec<String>,
    /// Stop the run when the cost its API-key agents report reaches this many
    /// US dollars (docs/design/multi-agent-workflows.md §4.4).
    pub spend_cap_usd: Option<f64>,
    pub steps: Vec<Step>,
    /// Canvas positions by step id. The runner ignores them.
    pub layout: BTreeMap<String, (f64, f64)>,
}

impl Workflow {
    /// The normal form as JSON: what a client draws and web stores beside the text.
    pub fn to_json(&self) -> Value {
        let mut inputs = Map::new();
        for (name, input) in &self.inputs {
            let mut o = json!({ "type": input.kind });
            if let Some(d) = &input.default {
                o["default"] = d.clone();
            }
            inputs.insert(name.clone(), o);
        }
        let mut steps = Vec::new();
        for s in &self.steps {
            steps.push(step_json(s));
        }
        let mut layout = Map::new();
        for (id, (x, y)) in &self.layout {
            layout.insert(id.clone(), json!([x, y]));
        }
        let mut out = json!({
            "schema": WORKFLOW_SCHEMA,
            "name": self.name,
            "inputs": inputs,
            "steps": steps,
            "layout": layout,
        });
        if let Some(d) = &self.description {
            out["description"] = json!(d);
        }
        if !self.stop_on.is_empty() {
            out["stop_on"] = json!(self.stop_on);
        }
        if let Some(c) = self.spend_cap_usd {
            out["spend_cap_usd"] = json!(c);
        }
        out
    }
}

fn step_json(s: &Step) -> Value {
    let kind = match s.kind {
        StepKind::Agent => "agent",
        StepKind::Gate => "gate",
    };
    let mut o = json!({ "id": s.id, "kind": kind, "after": s.after });
    if let Some(r) = &s.role {
        o["role"] = json!({ "id": r.id });
        if let Some(v) = r.version {
            o["role"]["version"] = json!(v);
        }
    }
    if let Some(a) = &s.agent {
        o["agent"] = json!({ "plugin": a.plugin, "args": a.args });
    }
    match &s.fanout {
        Some(Fanout::Count(n)) => o["fanout"] = json!(n),
        Some(Fanout::Input(name)) => o["fanout"] = json!({ "input": name }),
        None => {}
    }
    if !s.alternate.is_empty() {
        o["alternate"] = json!(s.alternate);
    }
    if !s.stop_on.is_empty() {
        o["stop_on"] = json!(s.stop_on);
    }
    if let Some(list) = &s.subagents {
        o["subagents"] = json!(list);
    }
    for (key, v) in [
        ("worktree", &s.worktree),
        ("prompt", &s.prompt),
        ("needs_you", &s.needs_you),
        ("title", &s.title),
        ("done_when", &s.done_when),
    ] {
        if let Some(v) = v {
            o[key] = json!(v);
        }
    }
    o
}

/// What [`parse`] found. `workflow` is `None` when an error stands in its way.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Parsed {
    pub workflow: Option<Workflow>,
    /// Keys the schema does not name, dotted; kept in the text.
    pub unknown: Vec<String>,
    pub problems: Vec<WorkflowProblem>,
}

/// Read a workflow file.
pub fn parse(text: &str) -> Parsed {
    if text.len() > MAX_WORKFLOW_BYTES {
        return Parsed {
            problems: vec![WorkflowProblem::new(
                Severity::Error,
                "too_large",
                "",
                format!(
                    "This file is larger than {} KiB. Shorten the prompts or split the team.",
                    MAX_WORKFLOW_BYTES / 1024
                ),
            )],
            ..Parsed::default()
        };
    }
    let doc = match ImDocument::parse(text) {
        Ok(doc) => doc,
        Err(e) => {
            let mut p = WorkflowProblem::new(
                Severity::Error,
                "toml",
                "",
                format!(
                    "This is not valid TOML: {}. Fix the text and apply it again.",
                    e.message().trim_end_matches('.')
                ),
            );
            p.line = e.span().map(|s| line_at(text, s.start));
            return Parsed {
                problems: vec![p],
                ..Parsed::default()
            };
        }
    };
    let root = item_json(doc.as_item());
    let mut c = Reader::default();
    let workflow = c.workflow(root.as_object().unwrap_or(&Map::new()));
    let mut problems = c.problems;
    fill_lines(&mut problems, text);
    let blocked = problems.iter().any(|p| p.severity == Severity::Error);
    let mut unknown = c.unknown;
    unknown.sort();
    Parsed {
        workflow: if blocked { None } else { Some(workflow) },
        unknown,
        problems,
    }
}

/// The line of each problem that has a path into the text and none yet.
pub fn fill_lines(problems: &mut [WorkflowProblem], text: &str) {
    let Ok(doc) = ImDocument::parse(text) else {
        return;
    };
    for p in problems {
        if p.line.is_none() && !p.path.is_empty() {
            p.line = span_of(doc.as_item(), &p.path).map(|s| line_at(text, s.start));
        }
    }
}

/// The span of the deepest part of `path` the document has.
fn span_of(root: &Item, path: &str) -> Option<Range<usize>> {
    let mut item = root;
    let mut span = None;
    for part in path.split('.') {
        let next = match part.parse::<usize>() {
            Ok(i) => item.get(i),
            Err(_) => item.get(part),
        };
        let Some(next) = next else {
            break;
        };
        item = next;
        span = item.span().or(span);
    }
    span
}

fn line_at(text: &str, at: usize) -> u32 {
    let head = text.as_bytes().get(..at).unwrap_or(text.as_bytes());
    let newlines = head.iter().filter(|b| **b == b'\n').count();
    u32::try_from(newlines + 1).unwrap_or(u32::MAX)
}

/// A TOML item as JSON (dates become their text; a float JSON cannot hold, `null`).
pub(crate) fn item_json(item: &Item) -> Value {
    match item {
        Item::None => Value::Null,
        Item::Value(v) => value_json(v),
        Item::Table(t) => {
            let mut o = Map::new();
            for (k, x) in t.iter() {
                o.insert(k.to_string(), item_json(x));
            }
            Value::Object(o)
        }
        Item::ArrayOfTables(a) => {
            let mut out = Vec::new();
            for t in a.iter() {
                let mut o = Map::new();
                for (k, x) in t.iter() {
                    o.insert(k.to_string(), item_json(x));
                }
                out.push(Value::Object(o));
            }
            Value::Array(out)
        }
    }
}

fn value_json(v: &toml_edit::Value) -> Value {
    use toml_edit::Value as V;
    match v {
        V::String(s) => json!(s.value()),
        V::Integer(i) => json!(i.value()),
        V::Float(f) => Number::from_f64(*f.value()).map_or(Value::Null, Value::Number),
        V::Boolean(b) => json!(b.value()),
        V::Datetime(d) => json!(d.value().to_string()),
        V::Array(a) => Value::Array(a.iter().map(value_json).collect()),
        V::InlineTable(t) => {
            let mut o = Map::new();
            for (k, x) in t.iter() {
                o.insert(k.to_string(), value_json(x));
            }
            Value::Object(o)
        }
    }
}

/// `{inputs.<name>}`, the whole of the text.
fn input_template(s: &str) -> Option<&str> {
    s.strip_prefix("{inputs.")?
        .strip_suffix('}')
        .filter(|n| input_name_ok(n))
}

/// `[a-z0-9_-]{1,32}`: an input's name.
fn input_name_ok(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// `<id>` or `<id>@<version>`.
fn role_ref(s: &str) -> Option<RoleRef> {
    match s.split_once('@') {
        None => role_id_ok(s).then(|| RoleRef {
            id: s.to_string(),
            version: None,
        }),
        Some((id, v)) => {
            let version = v.parse::<u64>().ok().filter(|n| *n >= 1 && !v.starts_with('+'))?;
            role_id_ok(id).then(|| RoleRef {
                id: id.to_string(),
                version: Some(version),
            })
        }
    }
}

#[derive(Default)]
struct Reader {
    problems: Vec<WorkflowProblem>,
    unknown: Vec<String>,
}

impl Reader {
    fn bad(&mut self, path: &str, code: &'static str, message: String) {
        self.problems
            .push(WorkflowProblem::new(Severity::Error, code, path, message));
    }

    fn note_unknown(&mut self, o: &Map<String, Value>, known: &[&str], prefix: &str) {
        for key in o.keys() {
            if !known.contains(&key.as_str()) {
                self.unknown.push(format!("{prefix}{key}"));
            }
        }
    }

    /// An optional line of text no longer than `max` characters.
    fn text(&mut self, v: Option<&Value>, path: &str, who: &str, key: &str, max: usize) -> Option<String> {
        let v = v?;
        let Some(s) = v.as_str() else {
            self.bad(
                path,
                "invalid",
                format!("{who}: \"{key}\" must be text. Put it in quotes."),
            );
            return None;
        };
        if s.chars().count() > max {
            self.bad(
                path,
                "too_long",
                format!("{who}: \"{key}\" is longer than {max} characters. Shorten it."),
            );
            return None;
        }
        Some(s.to_string())
    }

    /// A word from `allowed`, or a list of them.
    fn words(&mut self, v: Option<&Value>, path: &str, who: &str, key: &str, allowed: &[&str]) -> Vec<String> {
        let Some(v) = v else {
            return Vec::new();
        };
        let list = match v {
            Value::String(_) => vec![v.clone()],
            Value::Array(a) => a.clone(),
            _ => Vec::new(),
        };
        let mut out = Vec::new();
        let good = !list.is_empty() || v.is_array();
        for x in &list {
            match x.as_str() {
                Some(s) if allowed.contains(&s) => out.push(s.to_string()),
                _ => {
                    self.bad(
                        path,
                        "invalid",
                        format!("{who}: \"{key}\" can only name {}.", allowed.join(" or ")),
                    );
                    return Vec::new();
                }
            }
        }
        if !good {
            self.bad(
                path,
                "invalid",
                format!("{who}: \"{key}\" can only name {}.", allowed.join(" or ")),
            );
        }
        out
    }

    /// A list of ids; one id alone counts when `one` is set.
    fn ids(&mut self, v: &Value, path: &str, who: &str, key: &str, one: bool, max: usize) -> Vec<String> {
        let list = match v {
            Value::String(_) if one => vec![v.clone()],
            Value::Array(a) => a.clone(),
            _ => {
                self.bad(
                    path,
                    "invalid",
                    format!("{who}: \"{key}\" must be a list of names, like [\"build\"]."),
                );
                return Vec::new();
            }
        };
        if list.len() > max {
            self.bad(
                path,
                "too_many",
                format!("{who}: \"{key}\" has more than {max} names. Remove some."),
            );
            return Vec::new();
        }
        let mut out: Vec<String> = Vec::new();
        for (i, x) in list.iter().enumerate() {
            let at = if v.is_array() {
                format!("{path}.{i}")
            } else {
                path.to_string()
            };
            match x.as_str() {
                Some(s) if role_id_ok(s) => {
                    if out.iter().any(|o| o == s) {
                        self.bad(
                            &at,
                            "duplicate",
                            format!("{who}: \"{key}\" names \"{s}\" twice. Remove one."),
                        );
                    } else {
                        out.push(s.to_string());
                    }
                }
                _ => self.bad(
                    &at,
                    "invalid",
                    format!("{who}: every name in \"{key}\" must be 2 to 32 lowercase letters, digits or hyphens."),
                ),
            }
        }
        out
    }

    fn workflow(&mut self, o: &Map<String, Value>) -> Workflow {
        self.note_unknown(o, TOP_KEYS, "");
        if let Some(s) = o.get("schema") {
            if s.as_u64() != Some(WORKFLOW_SCHEMA) {
                self.bad(
                    "schema",
                    "schema",
                    format!("Only schema {WORKFLOW_SCHEMA} is understood. Set \"schema\" to {WORKFLOW_SCHEMA}."),
                );
            }
        }
        let name = self.text(o.get("name"), "name", "This team", "name", MAX_NAME_CHARS);
        let name = name.unwrap_or_default();
        if name.trim().is_empty() && !self.problems.iter().any(|p| p.path == "name") {
            self.bad(
                "name",
                "required",
                "This team needs a name. Add a \"name\" line at the top.".to_string(),
            );
        }
        let description = self.text(
            o.get("description"),
            "description",
            "This team",
            "description",
            MAX_TITLE_CHARS,
        );
        let inputs = self.inputs(o.get("inputs"));
        let stop_on = self.words(o.get("stop_on"), "stop_on", "This team", "stop_on", STOP_ON);
        let spend_cap_usd = match o.get("spend_cap_usd") {
            None => None,
            Some(v) => match v
                .as_f64()
                .filter(|c| c.is_finite() && *c > 0.0 && *c <= MAX_SPEND_CAP_USD)
            {
                Some(c) => Some(c),
                None => {
                    self.bad(
                        "spend_cap_usd",
                        "invalid",
                        format!("This team: \"spend_cap_usd\" must be a number of dollars above 0 and at most {MAX_SPEND_CAP_USD}."),
                    );
                    None
                }
            },
        };
        let steps = self.steps(o.get("step"));
        let layout = self.layout(o.get("layout"));
        Workflow {
            name,
            description,
            inputs,
            stop_on,
            spend_cap_usd,
            steps,
            layout,
        }
    }

    fn inputs(&mut self, v: Option<&Value>) -> BTreeMap<String, Input> {
        let mut out = BTreeMap::new();
        let Some(v) = v else {
            return out;
        };
        let Some(o) = v.as_object() else {
            self.bad(
                "inputs",
                "invalid",
                "\"inputs\" must be a table, like inputs = { task = { type = \"text\" } }.".to_string(),
            );
            return out;
        };
        if o.len() > MAX_INPUTS {
            self.bad(
                "inputs",
                "too_many",
                format!("This team has more than {MAX_INPUTS} inputs. Remove some."),
            );
            return out;
        }
        for (name, x) in o {
            let path = format!("inputs.{name}");
            if !input_name_ok(name) {
                self.bad(
                    &path,
                    "invalid",
                    format!(
                        "Input \"{name}\" needs a name of 1 to 32 lowercase letters, digits, hyphens or underscores."
                    ),
                );
                continue;
            }
            let Some(input) = x.as_object() else {
                self.bad(
                    &path,
                    "invalid",
                    format!("Input \"{name}\" must be a table, like {{ type = \"text\" }}."),
                );
                continue;
            };
            self.note_unknown(input, INPUT_KEYS, &format!("{path}."));
            let kind = input.get("type").and_then(Value::as_str).unwrap_or("text");
            if !INPUT_TYPES.contains(&kind) {
                self.bad(
                    &format!("{path}.type"),
                    "invalid",
                    format!("Input \"{name}\" must have type {}.", INPUT_TYPES.join(" or ")),
                );
                continue;
            }
            let default = input.get("default").cloned();
            let fits = match &default {
                None => true,
                Some(d) if kind == "int" => d.is_i64(),
                Some(d) => d.is_string(),
            };
            if !fits {
                self.bad(
                    &format!("{path}.default"),
                    "invalid",
                    format!("The default of input \"{name}\" must match its type, {kind}."),
                );
                continue;
            }
            out.insert(
                name.clone(),
                Input {
                    kind: kind.to_string(),
                    default,
                },
            );
        }
        out
    }

    fn steps(&mut self, v: Option<&Value>) -> Vec<Step> {
        let mut out: Vec<Step> = Vec::new();
        let Some(v) = v else {
            return out;
        };
        let Some(list) = v.as_array() else {
            self.bad("step", "invalid", "Steps are written as [[step]] tables.".to_string());
            return out;
        };
        if list.len() > MAX_STEPS {
            self.bad(
                "step",
                "too_many",
                format!("This team has more than {MAX_STEPS} steps. Remove some."),
            );
            return out;
        }
        for (i, x) in list.iter().enumerate() {
            let path = format!("step.{i}");
            let Some(o) = x.as_object() else {
                self.bad(&path, "invalid", "Steps are written as [[step]] tables.".to_string());
                continue;
            };
            let step = self.step(o, &path, i);
            if !step.id.is_empty() && out.iter().any(|s| s.id == step.id) {
                self.bad(
                    &format!("{path}.id"),
                    "step_id_duplicate",
                    format!("Two steps are called \"{}\". Give each step its own id.", step.id),
                );
            }
            out.push(step);
        }
        out
    }

    fn step(&mut self, o: &Map<String, Value>, path: &str, i: usize) -> Step {
        self.note_unknown(o, STEP_KEYS, &format!("{path}."));
        let id = match o.get("id").and_then(Value::as_str) {
            Some(s) if role_id_ok(s) && s != "inputs" => s.to_string(),
            Some("inputs") => {
                self.bad(
                    &format!("{path}.id"),
                    "step_id",
                    format!(
                        "Step {}: \"inputs\" is reserved for the team's inputs. Pick another id.",
                        i + 1
                    ),
                );
                String::new()
            }
            _ => {
                self.bad(
                    &format!("{path}.id"),
                    "step_id",
                    format!(
                        "Step {} needs an \"id\" of 2 to 32 lowercase letters, digits or hyphens.",
                        i + 1
                    ),
                );
                String::new()
            }
        };
        let who = if id.is_empty() {
            format!("Step {}", i + 1)
        } else {
            format!("Step \"{id}\"")
        };
        let kind = match o.get("kind") {
            None => StepKind::Agent,
            Some(v) if v.as_str() == Some("agent") => StepKind::Agent,
            Some(v) if v.as_str() == Some("gate") => StepKind::Gate,
            Some(_) => {
                self.bad(
                    &format!("{path}.kind"),
                    "invalid",
                    format!("{who}: \"kind\" must be \"agent\" or \"gate\"."),
                );
                StepKind::Agent
            }
        };
        let role = match o.get("role") {
            None => None,
            Some(v) => {
                let r = v.as_str().and_then(role_ref);
                if r.is_none() {
                    self.bad(
                        &format!("{path}.role"),
                        "role_ref",
                        format!("{who}: \"role\" must be a role id, or an id and a version like \"reviewer@4\"."),
                    );
                }
                r
            }
        };
        let agent = self.agent(o.get("agent"), path, &who);
        let fanout = self.fanout(o.get("fanout"), path, &who);
        let alternate = match o.get("alternate") {
            None => Vec::new(),
            Some(v) => self.ids(
                v,
                &format!("{path}.alternate"),
                &who,
                "alternate",
                false,
                MAX_FANOUT as usize,
            ),
        };
        let subagents = o
            .get("subagents")
            .map(|v| self.ids(v, &format!("{path}.subagents"), &who, "subagents", false, MAX_SUBAGENTS));
        let after = match o.get("after") {
            None => Vec::new(),
            Some(v) => self.ids(v, &format!("{path}.after"), &who, "after", true, MAX_STEPS),
        };
        let prompt = o.get("prompt").and_then(|v| match v.as_str() {
            Some(s) if s.len() > MAX_PROMPT_BYTES => {
                self.bad(
                    &format!("{path}.prompt"),
                    "too_long",
                    format!(
                        "{who}: the prompt is longer than {} KiB. Shorten it.",
                        MAX_PROMPT_BYTES / 1024
                    ),
                );
                None
            }
            Some(s) => Some(s.to_string()),
            None => {
                self.bad(
                    &format!("{path}.prompt"),
                    "invalid",
                    format!("{who}: \"prompt\" must be text. Put it in quotes."),
                );
                None
            }
        });
        let worktree = self.text(
            o.get("worktree"),
            &format!("{path}.worktree"),
            &who,
            "worktree",
            MAX_LINE_CHARS,
        );
        let title = self.text(o.get("title"), &format!("{path}.title"), &who, "title", MAX_TITLE_CHARS);
        let done_when = self.text(
            o.get("done_when"),
            &format!("{path}.done_when"),
            &who,
            "done_when",
            MAX_LINE_CHARS,
        );
        let needs_you = self.text(
            o.get("needs_you"),
            &format!("{path}.needs_you"),
            &who,
            "needs_you",
            MAX_LINE_CHARS,
        );
        let stop_on = self.words(o.get("stop_on"), &format!("{path}.stop_on"), &who, "stop_on", STOP_ON);

        let allowed_needs = if kind == StepKind::Gate { GATE_NEEDS } else { STEP_NEEDS };
        if let Some(n) = &needs_you {
            if !allowed_needs.contains(&n.as_str()) {
                self.bad(
                    &format!("{path}.needs_you"),
                    "invalid",
                    format!("{who}: \"needs_you\" must be {} here.", allowed_needs.join(" or ")),
                );
            }
        }
        match kind {
            StepKind::Gate => {
                for key in NOT_ON_A_GATE {
                    if o.contains_key(*key) {
                        self.bad(
                            &format!("{path}.{key}"),
                            "gate_field",
                            format!("{who} is a gate, which starts no agent, so it can't have \"{key}\". Remove it."),
                        );
                    }
                }
                if needs_you.is_none() && !o.contains_key("needs_you") {
                    self.bad(
                        &format!("{path}.kind"),
                        "gate_needs_you",
                        format!("{who} is a gate and needs \"needs_you\": {}.", GATE_NEEDS.join(", ")),
                    );
                }
                if title.as_deref().is_none_or(|t| t.trim().is_empty())
                    && !self.problems.iter().any(|p| p.path == format!("{path}.title"))
                {
                    self.bad(
                        &format!("{path}.kind"),
                        "gate_title",
                        format!("{who} is a gate and needs a \"title\": the question it asks you."),
                    );
                }
            }
            StepKind::Agent => {
                if !o.contains_key("role") && !o.contains_key("agent") && !o.contains_key("alternate") {
                    self.bad(
                        path,
                        "step_agent",
                        format!("{who} doesn't say who does the work. Give it a \"role\" or an \"agent\"."),
                    );
                }
            }
        }
        Step {
            id,
            kind,
            role,
            agent,
            fanout,
            alternate,
            worktree,
            prompt,
            subagents,
            after,
            needs_you,
            title,
            done_when,
            stop_on,
        }
    }

    fn agent(&mut self, v: Option<&Value>, path: &str, who: &str) -> Option<AgentSpec> {
        let v = v?;
        let at = format!("{path}.agent");
        let Some(o) = v.as_object() else {
            self.bad(
                &at,
                "invalid",
                format!("{who}: \"agent\" must be a table, like {{ plugin = \"claude\" }}."),
            );
            return None;
        };
        self.note_unknown(o, AGENT_KEYS, &format!("{at}."));
        let Some(plugin) = o.get("plugin").and_then(Value::as_str).filter(|p| role_id_ok(p)) else {
            self.bad(
                &format!("{at}.plugin"),
                "invalid",
                format!("{who}: \"agent\" must name a \"plugin\", like {{ plugin = \"claude\" }}."),
            );
            return None;
        };
        let mut args = Vec::new();
        if let Some(a) = o.get("args") {
            let list = a.as_array().map(Vec::as_slice).unwrap_or(&[]);
            let fits = a.is_array()
                && list.len() <= MAX_ARGS
                && list
                    .iter()
                    .all(|x| x.as_str().is_some_and(|s| s.chars().count() <= MAX_ARG_CHARS));
            if !fits {
                self.bad(
                    &format!("{at}.args"),
                    "invalid",
                    format!("{who}: \"args\" must be a list of at most {MAX_ARGS} short texts."),
                );
                return None;
            }
            for x in list {
                args.extend(x.as_str().map(str::to_string));
            }
        }
        Some(AgentSpec {
            plugin: plugin.to_string(),
            args,
        })
    }

    fn fanout(&mut self, v: Option<&Value>, path: &str, who: &str) -> Option<Fanout> {
        let v = v?;
        let found = match v {
            Value::Number(_) => v.as_u64().filter(|n| (1..=MAX_FANOUT).contains(n)).map(Fanout::Count),
            Value::String(s) => input_template(s).map(|n| Fanout::Input(n.to_string())),
            _ => None,
        };
        if found.is_none() {
            self.bad(
                &format!("{path}.fanout"),
                "invalid",
                format!("{who}: \"fanout\" must be a whole number from 1 to {MAX_FANOUT}, or an input like \"{{inputs.n}}\"."),
            );
        }
        found
    }

    /// A position the canvas can't read loses the position, not the team: the
    /// runner ignores this table.
    fn layout(&mut self, v: Option<&Value>) -> BTreeMap<String, (f64, f64)> {
        let mut out = BTreeMap::new();
        let Some(v) = v else {
            return out;
        };
        let Some(o) = v.as_object() else {
            self.problems.push(WorkflowProblem::new(
                Severity::Warning,
                "layout",
                "layout",
                "\"layout\" must be a table of positions, so the canvas will arrange this team itself.",
            ));
            return out;
        };
        for (id, x) in o {
            let pair = x
                .as_array()
                .filter(|a| a.len() == 2)
                .and_then(|a| Some((a[0].as_f64()?, a[1].as_f64()?)));
            match pair {
                Some(p) => {
                    out.insert(id.clone(), p);
                }
                None => self.problems.push(WorkflowProblem::new(
                    Severity::Warning,
                    "layout",
                    format!("layout.{id}"),
                    format!("The position of \"{id}\" must be two numbers, like [80, 140], so the canvas will place it itself."),
                )),
            }
        }
        out
    }
}
