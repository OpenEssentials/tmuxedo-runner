//! `[[widget]]` in a plugin manifest: widget schema v1 (`widget.v1`,
//! docs/design/widgets.md §7, docs/protocol.md "Plugin widgets"). A plugin
//! widget is declarative: it names one of the runner's standard data channels
//! and lists display items bound to fields of it; `tmuxedo widget
//! <plugin>:<name>` draws it with the same renderer, tiers and rules as the
//! built-in widgets. No plugin code runs, nothing is executed, no shell, no
//! network: a field path and `{field}` placeholders are all a widget can say.

use super::manifest::Manifest;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The schema version this host draws.
pub const WIDGET_SCHEMA: &str = "widget.v1";
/// Data channels a plugin widget may read: the built-in widgets' own, and
/// `custom`, fed by the plugin's helper in `widget_data` frames
/// (crate::plugin_helper).
pub const WIDGET_CHANNELS: &[&str] = &["usage", "machine", "agents", "needs", "custom"];
/// Display primitives of v1. A kind this host does not know is drawn as the
/// item's `text` (newer minor versions add primitives).
pub const WIDGET_KINDS: &[&str] = &["gauge", "sparkline", "value", "text", "table", "list"];
/// Widgets one plugin may declare.
pub const WIDGET_MAX: usize = 8;
/// Items in one widget.
pub const WIDGET_MAX_ITEMS: usize = 12;
/// Columns in a table item.
pub const WIDGET_MAX_COLUMNS: usize = 6;
/// Longest template, label or title (characters).
pub const WIDGET_MAX_TEXT: usize = 120;

/// One `[[widget]]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WidgetDecl {
    /// `[a-z0-9-]{1,24}`; run as `tmuxedo widget <plugin>:<name>`.
    pub name: String,
    /// The frame's title ("Plan limits").
    pub title: String,
    /// One of [`WIDGET_CHANNELS`].
    pub data: String,
    /// `[cols, rows]` below which the widget is at its micro tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<[u16; 2]>,
    /// The size clients give it: `{cols = "full" | n, rows = n | [a, b]}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred: Option<Value>,
    #[serde(default)]
    pub items: Vec<WidgetItem>,
}

/// One display item. `bind` picks the instances (one per match); the
/// templates are read relative to each. Fields a newer minor version adds
/// are ignored (its `text` stands in).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WidgetItem {
    pub kind: String,
    /// `a.b[*].c[key=value]`: object keys, `[*]` for every element of a list,
    /// `[key=value]` for the elements whose field equals the text. Empty: the
    /// channel's whole answer.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The label's declared short form (labels never shrink otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<String>,
    /// gauge: a number from 0 to `max`; value: any text; sparkline: a list of numbers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// gauge: the full mark (default 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// gauge: when it resets, Unix seconds (or milliseconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<String>,
    /// text and list: the line; any kind: the fallback for a host that does not know it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// table: one template per column.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    /// 1 is kept longest when space runs out; default 5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u8>,
}

impl WidgetItem {
    pub fn priority(&self) -> u8 {
        self.priority.unwrap_or(5)
    }
}

/// One path part: a key, then `[*]`, `[key=value]` or nothing.
fn part_ok(p: &str) -> bool {
    let (key, sel) = match p.find('[') {
        Some(i) => (&p[..i], Some(&p[i..])),
        None => (p, None),
    };
    let key_ok = |k: &str| !k.is_empty() && k.len() <= 40 && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !key_ok(key) {
        return false;
    }
    match sel {
        None => true,
        Some("[*]") => true,
        Some(s) => {
            let Some(inner) = s.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
                return false;
            };
            match inner.split_once('=') {
                Some((k, v)) => {
                    key_ok(k)
                        && !v.is_empty()
                        && v.len() <= 40
                        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                }
                None => false,
            }
        }
    }
}

/// A `bind` path ([`WidgetItem::bind`]).
pub fn bind_ok(path: &str) -> bool {
    path.is_empty() || (path.len() <= WIDGET_MAX_TEXT && path.split('.').all(part_ok))
}

/// A template: text with `{a.b}` field placeholders and nothing else in braces.
pub fn template_ok(t: &str) -> Result<(), String> {
    if t.chars().count() > WIDGET_MAX_TEXT {
        return Err(format!("longer than {WIDGET_MAX_TEXT} characters"));
    }
    if t.chars().any(char::is_control) {
        return Err("has a control character".into());
    }
    let mut rest = t;
    while let Some(i) = rest.find(['{', '}']) {
        if rest.as_bytes()[i] == b'}' {
            return Err("has a } without {".into());
        }
        let after = &rest[i + 1..];
        let Some(j) = after.find('}') else {
            return Err("has a { without }".into());
        };
        let field = &after[..j];
        let ok = !field.is_empty()
            && field
                .split('.')
                .all(|p| !p.is_empty() && p.len() <= 40 && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        if !ok {
            return Err(format!("{{{field}}} is not a field name"));
        }
        rest = &after[j + 1..];
    }
    Ok(())
}

fn name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 24
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn preferred_ok(v: &Value) -> bool {
    let Some(o) = v.as_object() else { return false };
    let small = |x: &Value| x.as_u64().is_some_and(|n| (1..=500).contains(&n));
    o.keys().all(|k| k == "cols" || k == "rows")
        && o.get("cols").is_none_or(|c| c.as_str() == Some("full") || small(c))
        && o.get("rows").is_none_or(|r| {
            small(r)
                || r.as_array()
                    .is_some_and(|a| a.len() == 2 && a.iter().all(small) && a[0].as_u64() <= a[1].as_u64())
        })
}

impl WidgetDecl {
    /// Every problem with this widget (`widget <name>: …`).
    pub fn problems(&self) -> Vec<String> {
        let mut e = vec![];
        let w = format!("widget {}", self.name);
        if !name_ok(&self.name) {
            e.push(format!("widget name {:?} must match [a-z0-9-]{{1,24}}", self.name));
        }
        let title_len = self.title.trim().chars().count();
        if title_len == 0 || title_len > 40 || self.title.chars().any(char::is_control) {
            e.push(format!("{w}: title must be 1–40 characters"));
        }
        if !WIDGET_CHANNELS.contains(&self.data.as_str()) {
            e.push(format!("{w}: data {:?} is not one of {WIDGET_CHANNELS:?}", self.data));
        }
        if let Some([c, r]) = self.min {
            if c == 0 || r == 0 || c > 500 || r > 200 {
                e.push(format!("{w}: min must be between [1, 1] and [500, 200]"));
            }
        }
        if let Some(p) = &self.preferred {
            if !preferred_ok(p) {
                e.push(format!(
                    "{w}: preferred must be {{cols = \"full\" | n, rows = n | [a, b]}}"
                ));
            }
        }
        if self.items.is_empty() {
            e.push(format!("{w}: no items"));
        }
        if self.items.len() > WIDGET_MAX_ITEMS {
            e.push(format!("{w}: at most {WIDGET_MAX_ITEMS} items"));
        }
        for (i, it) in self.items.iter().enumerate() {
            let at = format!("{w} items[{i}]");
            if !bind_ok(&it.bind) {
                e.push(format!("{at}: bind {:?} is not a field path", it.bind));
            }
            let mut templates: Vec<(&str, &String)> = vec![];
            templates.extend(it.label.iter().map(|t| ("label", t)));
            templates.extend(it.short.iter().map(|t| ("short", t)));
            templates.extend(it.value.iter().map(|t| ("value", t)));
            templates.extend(it.reset.iter().map(|t| ("reset", t)));
            templates.extend(it.text.iter().map(|t| ("text", t)));
            templates.extend(it.columns.iter().map(|t| ("columns", t)));
            for (k, t) in templates {
                if let Err(why) = template_ok(t) {
                    e.push(format!("{at}.{k} {why}"));
                }
            }
            if let Some(u) = &it.unit {
                if u.chars().count() > 8 || u.chars().any(|c| c.is_control() || c == '{' || c == '}') {
                    e.push(format!("{at}.unit must be at most 8 plain characters"));
                }
            }
            if let Some(m) = it.max {
                if !(m.is_finite() && m > 0.0) {
                    e.push(format!("{at}.max must be a positive number"));
                }
            }
            if it.priority == Some(0) {
                e.push(format!("{at}.priority starts at 1"));
            }
            match it.kind.as_str() {
                "gauge" | "sparkline" | "value" if it.value.is_none() => {
                    e.push(format!("{at}: a {} needs value", it.kind));
                }
                "text" | "list" if it.text.is_none() => e.push(format!("{at}: a {} needs text", it.kind)),
                "table" if it.columns.is_empty() || it.columns.len() > WIDGET_MAX_COLUMNS => {
                    e.push(format!("{at}: a table needs 1–{WIDGET_MAX_COLUMNS} columns"));
                }
                k if !WIDGET_KINDS.contains(&k) && it.text.is_none() => {
                    e.push(format!(
                        "{at}: kind {k:?} is not one of {WIDGET_KINDS:?} and has no text to show instead"
                    ));
                }
                _ => {}
            }
        }
        e
    }
}

impl Manifest {
    pub(super) fn lint_widgets(&self, e: &mut Vec<String>) {
        if self.widget.len() > WIDGET_MAX {
            e.push(format!("at most {WIDGET_MAX} widgets"));
        }
        for (i, w) in self.widget.iter().enumerate() {
            if self.widget[..i].iter().any(|o| o.name == w.name) {
                e.push(format!("duplicate widget name {:?}", w.name));
            }
            e.extend(w.problems());
        }
    }
}
