//! Format-preserving edits of a workflow file (docs/design/agent-team-builder.md
//! §3.9, D-24). The text is the canonical form: the canvas and the list editor
//! send small edits, and every comment, key order and unknown key they didn't
//! touch stays as it was, byte for byte. Golden cases are in
//! `packages/protocol/fixtures/workflows/`.
//!
//! All edits of one call apply, or none do.

use serde_json::Value;
use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value as TomlValue};

use crate::workflow::MAX_WORKFLOW_BYTES;

/// Edits in one call.
pub const MAX_EDITS: usize = 256;

fn refused(message: impl Into<String>) -> String {
    message.into()
}

/// Apply edits, or say in a sentence why none were. A JSON list of `{op, ...}`:
///
/// - `{op: "set_top", key, value}`, `{op: "unset_top", key}`: a top-level key
/// - `{op: "set_step", step, key, value}`, `{op: "unset_step", step, key}`
/// - `{op: "add_step", fields}`: a new step after the last, `fields.id` first
/// - `{op: "remove_step", step}`: also takes it out of every `after` (those steps
///   then wait for what it waited for) and `[layout]`
/// - `{op: "move_step", step, before}`: to just before the step `before`, or last with no `before`; its comments go with it
/// - `{op: "set_layout", step, x, y}`, `{op: "unset_layout", step}`
pub fn edit(text: &str, edits: &Value) -> Result<String, String> {
    let Some(list) = edits.as_array() else {
        return Err(refused("The edits must be a list."));
    };
    if list.len() > MAX_EDITS {
        return Err(refused(format!("A single save can make at most {MAX_EDITS} edits.")));
    }
    if text.len() > MAX_WORKFLOW_BYTES {
        return Err(refused(format!(
            "This file is larger than {} KiB. Shorten it as text first.",
            MAX_WORKFLOW_BYTES / 1024
        )));
    }
    if list.is_empty() {
        return Ok(text.to_string());
    }
    let mut doc: DocumentMut = text.parse().map_err(|_| {
        refused("This file is not valid TOML, so it can only be changed as text. Fix it in the TOML tab.")
    })?;
    for e in list {
        apply(&mut doc, e)?;
    }
    let mut out = doc.to_string();
    // The parser reads every line ending as `\n`: give a CRLF file its own back.
    if text.contains("\r\n") && text.matches('\n').count() == text.matches("\r\n").count() {
        out = out.replace('\n', "\r\n");
    }
    // Nor does a file have to end in a newline because it was edited.
    if !text.is_empty() && !text.ends_with('\n') && out.ends_with('\n') {
        out.truncate(out.trim_end_matches(['\r', '\n']).len());
    }
    if out.len() > MAX_WORKFLOW_BYTES {
        return Err(refused(format!(
            "This edit would make the file larger than {} KiB.",
            MAX_WORKFLOW_BYTES / 1024
        )));
    }
    Ok(out)
}

fn field<'a>(e: &'a Value, key: &str) -> Result<&'a str, String> {
    let op = e.get("op").and_then(Value::as_str).unwrap_or("edit");
    e.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| refused(format!("The \"{op}\" edit needs \"{key}\".")))
}

fn apply(doc: &mut DocumentMut, e: &Value) -> Result<(), String> {
    match e.get("op").and_then(Value::as_str).unwrap_or("") {
        "set_top" => {
            let key = top_key(e)?;
            let value = toml_value(e.get("value"))?;
            set_key(doc.as_table_mut(), key, value);
        }
        "unset_top" => {
            doc.as_table_mut().remove(top_key(e)?);
        }
        "set_step" => {
            let key = field(e, "key")?;
            let value = toml_value(e.get("value"))?;
            set_key(step_table(doc, field(e, "step")?)?, key, value);
        }
        "unset_step" => {
            let key = field(e, "key")?;
            step_table(doc, field(e, "step")?)?.remove(key);
        }
        "add_step" => add_step(doc, e)?,
        "remove_step" => remove_step(doc, field(e, "step")?)?,
        "move_step" => move_step(doc, field(e, "step")?, e.get("before").and_then(Value::as_str))?,
        "set_layout" => {
            let step = field(e, "step")?;
            let (Some(x), Some(y)) = (e.get("x"), e.get("y")) else {
                return Err(refused("The \"set_layout\" edit needs \"x\" and \"y\"."));
            };
            let value = toml_value(Some(&Value::Array(vec![x.clone(), y.clone()])))?;
            set_key(
                layout_table(doc, true)?.ok_or_else(|| refused("There is no [layout] table."))?,
                step,
                value,
            );
        }
        "unset_layout" => {
            let step = field(e, "step")?;
            if let Some(t) = layout_table(doc, false)? {
                t.remove(step);
            }
        }
        other => return Err(refused(format!("There is no \"{other}\" edit."))),
    }
    Ok(())
}

/// A top-level key. Steps and positions have edits of their own, which keep their tables.
fn top_key(e: &Value) -> Result<&str, String> {
    let key = field(e, "key")?;
    if key == "step" || key == "layout" {
        return Err(refused(format!("\"{key}\" has edits of its own.")));
    }
    Ok(key)
}

fn steps_mut(doc: &mut DocumentMut) -> Result<Option<&mut ArrayOfTables>, String> {
    match doc.as_table_mut().get_mut("step") {
        None => Ok(None),
        Some(Item::ArrayOfTables(a)) => Ok(Some(a)),
        Some(_) => Err(refused("This file writes its steps as an inline list, so they can only be changed as text. Use [[step]] tables, or edit it in the TOML tab.")),
    }
}

fn step_table<'a>(doc: &'a mut DocumentMut, id: &str) -> Result<&'a mut Table, String> {
    steps_mut(doc)?
        .and_then(|steps| {
            steps
                .iter_mut()
                .find(|t| t.get("id").and_then(Item::as_str) == Some(id))
        })
        .ok_or_else(|| refused(format!("There is no step called \"{id}\".")))
}

fn layout_table(doc: &mut DocumentMut, create: bool) -> Result<Option<&mut Table>, String> {
    let root = doc.as_table_mut();
    if !root.contains_key("layout") {
        if !create {
            return Ok(None);
        }
        root.insert("layout", Item::Table(Table::new()));
    }
    match root.get_mut("layout") {
        Some(Item::Table(t)) => Ok(Some(t)),
        _ => Err(refused("This file writes [layout] inline, so positions can only be changed as text. Use a [layout] table, or edit it in the TOML tab.")),
    }
}

fn add_step(doc: &mut DocumentMut, e: &Value) -> Result<(), String> {
    let Some(fields) = e.get("fields").and_then(Value::as_object) else {
        return Err(refused("The \"add_step\" edit needs \"fields\"."));
    };
    let Some(id) = fields.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return Err(refused("A new step needs an \"id\"."));
    };
    if step_table(doc, id).is_ok() {
        return Err(refused(format!(
            "There is already a step called \"{id}\". Pick another id."
        )));
    }
    let mut t = Table::new();
    set_key(&mut t, "id", TomlValue::from(id));
    for (k, v) in fields {
        if k != "id" {
            set_key(&mut t, k, toml_value(Some(v))?);
        }
    }
    // A blank line between steps, as a person writes them.
    t.decor_mut().set_prefix("\n");
    match steps_mut(doc)? {
        Some(steps) => steps.push(t),
        None => {
            let mut steps = ArrayOfTables::new();
            steps.push(t);
            doc.as_table_mut().insert("step", Item::ArrayOfTables(steps));
        }
    }
    Ok(())
}

fn remove_step(doc: &mut DocumentMut, id: &str) -> Result<(), String> {
    let Some(steps) = steps_mut(doc)? else {
        return Err(refused(format!("There is no step called \"{id}\".")));
    };
    let Some(at) = steps
        .iter()
        .position(|t| t.get("id").and_then(Item::as_str) == Some(id))
    else {
        return Err(refused(format!("There is no step called \"{id}\".")));
    };
    let before = steps.get(at).map(after_names).unwrap_or_default();
    steps.remove(at);
    for t in steps.iter_mut() {
        if !after_names(t).iter().any(|a| a == id) {
            continue;
        }
        // A single name keeps its place in the table; only a list can lose one and grow.
        if let (Some(first), Some(true)) = (before.first(), t.get("after").map(|a| a.as_str().is_some())) {
            t["after"] = toml_edit::value(first.as_str());
        } else {
            drop_after(t, id);
        }
        // What waited for this step still waits for what this step waited for:
        // taking one out must not make the rest start side by side.
        for name in &before {
            add_after(t, name);
        }
    }
    if let Some(layout) = layout_table(doc, false).ok().flatten() {
        layout.remove(id);
    }
    Ok(())
}

/// Change where a step sits in the file. The text a table prints at follows its
/// `position`, not its place in the array, so the moved tables take over the
/// positions in array order. What is written above a step belongs to it and moves.
fn move_step(doc: &mut DocumentMut, id: &str, before: Option<&str>) -> Result<(), String> {
    let Some(steps) = steps_mut(doc)? else {
        return Err(refused(format!("There is no step called \"{id}\".")));
    };
    let at = |steps: &ArrayOfTables, id: &str| {
        steps
            .iter()
            .position(|t| t.get("id").and_then(Item::as_str) == Some(id))
            .ok_or_else(|| refused(format!("There is no step called \"{id}\".")))
    };
    let from = at(steps, id)?;
    if let Some(b) = before {
        at(steps, b)?;
    }
    if before == Some(id) {
        return Ok(());
    }
    let places: Vec<Option<usize>> = steps.iter().map(Table::position).collect();
    let mut tables: Vec<Table> = steps.iter().cloned().collect();
    let moved = tables.remove(from);
    let to = match before {
        Some(b) => tables
            .iter()
            .position(|t| t.get("id").and_then(Item::as_str) == Some(b))
            .unwrap_or(tables.len()),
        None => tables.len(),
    };
    tables.insert(to, moved);
    steps.clear();
    for (mut t, place) in tables.into_iter().zip(places) {
        if let Some(place) = place {
            t.set_position(place);
        }
        steps.push(t);
    }
    Ok(())
}

/// Take `id` out of a step's `after`, however it is written.
fn after_names(t: &Table) -> Vec<String> {
    match t.get("after") {
        Some(item) if item.as_str().is_some() => vec![item.as_str().unwrap_or_default().to_string()],
        Some(item) => item
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

fn add_after(t: &mut Table, name: &str) {
    let names = after_names(t);
    if names.iter().any(|a| a == name) {
        return;
    }
    if let Some(a) = t.get_mut("after").and_then(Item::as_array_mut) {
        a.push(name);
        return;
    }
    if names.is_empty() {
        t["after"] = toml_edit::value(name);
    } else {
        let mut a = toml_edit::Array::new();
        a.push(names[0].as_str());
        a.push(name);
        t["after"] = toml_edit::value(a);
    }
}

fn drop_after(t: &mut Table, id: &str) {
    let Some(item) = t.get_mut("after") else {
        return;
    };
    if item.as_str() == Some(id) {
        t.remove("after");
        return;
    }
    let Some(a) = item.as_array_mut() else {
        return;
    };
    let Some(at) = a.iter().position(|v| v.as_str() == Some(id)) else {
        return;
    };
    // An item's prefix holds the comment of the item before it, and the next
    // item's prefix holds this one's. So the next item takes over this prefix,
    // or, after the last item, what the array ends with.
    let lead = a.get(at).and_then(|v| v.decor().prefix()?.as_str().map(str::to_string));
    let _ = a.remove(at);
    if let Some(lead) = lead {
        match a.get_mut(at) {
            Some(next) => next.decor_mut().set_prefix(lead),
            None if lead.contains('#') => {
                let end = lead.rfind('\n').map_or(lead.len(), |n| n + 1);
                a.set_trailing(&lead[..end]);
            }
            None => {}
        }
    }
    if a.is_empty() {
        t.remove("after");
    }
}

/// Set a key. A value that is replaced keeps its decor (its trailing comment).
fn set_key(t: &mut Table, key: &str, mut value: TomlValue) {
    if let Some(old) = t.get(key).and_then(Item::as_value) {
        *value.decor_mut() = old.decor().clone();
    }
    match t.get_mut(key) {
        Some(item) => *item = Item::Value(value),
        None => {
            t.insert(key, Item::Value(value));
        }
    }
}

fn toml_value(v: Option<&Value>) -> Result<TomlValue, String> {
    let Some(v) = v else {
        return Err(refused("This edit needs a \"value\"."));
    };
    convert(v, 0)
}

fn convert(v: &Value, depth: usize) -> Result<TomlValue, String> {
    if depth > 8 {
        return Err(refused("This value is nested too deeply."));
    }
    Ok(match v {
        Value::Null => return Err(refused("TOML has no empty value: remove the key instead.")),
        Value::Bool(b) => TomlValue::from(*b),
        Value::String(s) => TomlValue::from(s.as_str()),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => TomlValue::from(i),
            (None, Some(f)) => TomlValue::from(f),
            _ => return Err(refused("This number doesn't fit in TOML.")),
        },
        Value::Array(list) => {
            let mut a = Array::new();
            for x in list {
                a.push_formatted(convert(x, depth + 1)?);
            }
            a.fmt();
            TomlValue::Array(a)
        }
        Value::Object(o) => {
            let mut t = InlineTable::new();
            for (k, x) in o {
                t.insert(k, convert(x, depth + 1)?);
            }
            t.fmt();
            TomlValue::InlineTable(t)
        }
    })
}
