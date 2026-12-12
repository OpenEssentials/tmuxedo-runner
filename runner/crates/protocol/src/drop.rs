//! Secret drop (docs/design/secret-drop.md; docs/protocol.md "Secret drop"):
//! a key handed to one pane or chat for a few minutes, sealed in the giver's
//! client to the runner's key. The TypeScript side is
//! packages/protocol/src/drop.ts; fixtures/secrets.json is checked by both.
//!
//! Everything here is read **strictly**: a field this runner does not know is
//! refused with `unknown_field` naming it, never ignored (§6, §9.6), so a
//! caller built ahead (a new policy field, a mode) fails loudly here instead
//! of getting the old behaviour.

use serde_json::{Map, Value};

/// Hello feature: drops in exec mode (§6). Listed in `hello.runner.features`
/// only by a runner that can also *use* a drop (`secret exec --drop`).
pub const FEATURE_SECRET_DROP: &str = "secret_drop";
/// Hello feature: the agent's hook guard covers drops (plan item `guard`):
/// while a pane holds a drop, its agent's `env`/`printenv`, `$NAME` and reads
/// of a drop file (`cat $TMUXEDO_SECRETS_DIR/NAME`) are denied.
pub const FEATURE_SECRET_DROP_GUARD: &str = "secret_drop_guard";
/// Hello feature: the pipe and FIFO file forms (§9.6).
pub const FEATURE_SECRET_DROP_FILE: &str = "secret_drop_file";
/// The runner tells the agent about a key handed to it (a note in the pane or
/// chat; never the value) and `secret list` shows drops with the time left.
pub const FEATURE_SECRET_DROP_NOTE: &str = "secret_drop_note";

/// Values shorter than this cannot be masked (the masker's `MIN_LEN`).
pub const MIN_VALUE_BYTES: usize = 8;
pub const MAX_VALUE_BYTES: usize = 8 * 1024;
pub const MIN_TTL_S: u64 = 60;
pub const MAX_TTL_S: u64 = 60 * 60;
pub const MAX_PROGRAMS: usize = 16;
pub const MAX_PROGRAM_CHARS: usize = 512;
pub const MAX_SEALED_BYTES: usize = 24 * 1024;
/// How long a dropped value stays in the mask list after it is accepted (§4.1).
pub const MASK_KEEP_S: u64 = 30 * 24 * 60 * 60;

/// The fields a `drop` frame may carry.
pub const DROP_FIELDS: &[&str] = &[
    "t", "id", "name", "target", "ttlSec", "uses", "modes", "programs", "sealed",
];
/// The runner method web gives a drop with (`machine.call`; `DROP_METHOD` in
/// `@tmuxedo/protocol/drop`). The answer is the ack: `{expiresAt}` or an error.
pub const METHOD: &str = "secret.drop";
/// The params of [`METHOD`] (`DropCallParams`): the sealed drop's shape in clear.
pub const CALL_FIELDS: &[&str] = &["id", "name", "target", "uses", "ttl_s", "modes", "programs", "sealed"];
/// The fields a `drop_revoke` frame may carry.
pub const DROP_REVOKE_FIELDS: &[&str] = &["t", "id"];
/// The fields of the sealed drop plaintext (§10).
pub const SEALED_FIELDS: &[&str] = &["v", "name", "value", "target", "uses", "ttl_s", "modes", "programs"];
/// The fields of the sealed mask copy (§4.1).
pub const MASK_FIELDS: &[&str] = &["v", "name", "value"];

pub fn drop_context(machine: &str, id: &str) -> String {
    format!("{machine}|drop:{id}")
}

pub fn drop_mask_context(machine: &str, id: &str) -> String {
    format!("{machine}|mask:drop:{id}")
}

/// `d_` + 8 to 62 base64url characters (the client picks it; both seals bind it).
pub fn valid_id(id: &str) -> bool {
    id.len() >= 10
        && id.len() <= 64
        && id.starts_with("d_")
        && id[2..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// An env var name: `[A-Z_][A-Z0-9_]{0,63}`.
pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_uppercase() || b[0] == b'_')
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Target {
    Pane(String),
    Chat(String),
}

impl Target {
    pub fn kind(&self) -> &'static str {
        match self {
            Target::Pane(_) => "pane",
            Target::Chat(_) => "chat",
        }
    }
    pub fn id(&self) -> &str {
        match self {
            Target::Pane(s) | Target::Chat(s) => s,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Uses {
    Once,
    UntilExpiry,
}

impl Uses {
    pub fn as_str(self) -> &'static str {
        match self {
            Uses::Once => "once",
            Uses::UntilExpiry => "until_expiry",
        }
    }
}

/// What a drop may be used for and how long: sealed with the value, and sent
/// beside it in clear; the runner enforces the sealed copy (§9.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub name: String,
    pub target: Target,
    pub ttl_s: u64,
    pub uses: Uses,
    /// `exec`, and `file` when the giver opted in.
    pub file: bool,
    pub programs: Vec<String>,
}

/// A `drop` frame as the gateway relays it: the clear policy and the sealed blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropFrame {
    pub id: String,
    pub policy: Policy,
    pub sealed: String,
}

/// Why a drop was refused (`drop_ack {error}`), or a use failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropError {
    pub code: &'static str,
    pub message: String,
    /// The offending field of `unknown_field` / `bad_request`.
    pub field: Option<String>,
}

impl DropError {
    pub fn new(code: &'static str, message: impl Into<String>) -> DropError {
        DropError {
            code,
            message: message.into(),
            field: None,
        }
    }
    fn field(code: &'static str, field: &str, message: impl Into<String>) -> DropError {
        DropError {
            code,
            message: message.into(),
            field: Some(field.to_string()),
        }
    }
}

fn strict(obj: &Map<String, Value>, allowed: &[&str], prefix: &str) -> Result<(), DropError> {
    match obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => {
            let path = format!("{prefix}{k}");
            Err(DropError::field(
                "unknown_field",
                &path,
                format!("unknown field: {path}"),
            ))
        }
        None => Ok(()),
    }
}

fn bad(field: &str, why: &str) -> DropError {
    DropError::field("bad_request", field, format!("{field}: {why}"))
}

fn str_field<'a>(obj: &'a Map<String, Value>, k: &str) -> Result<&'a str, DropError> {
    obj.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| bad(k, "required string"))
}

fn uses_of(v: Option<&Value>, k: &str) -> Result<Uses, DropError> {
    match v.and_then(Value::as_str) {
        Some("once") => Ok(Uses::Once),
        Some("until_expiry") => Ok(Uses::UntilExpiry),
        _ => Err(bad(k, "must be \"once\" or \"until_expiry\"")),
    }
}

fn ttl_of(v: Option<&Value>, k: &str) -> Result<u64, DropError> {
    match v.and_then(Value::as_u64) {
        Some(t) if (MIN_TTL_S..=MAX_TTL_S).contains(&t) => Ok(t),
        _ => Err(bad(k, &format!("must be {MIN_TTL_S} to {MAX_TTL_S} seconds"))),
    }
}

/// `["exec"]` or `["exec", "file"]`; a mode this runner does not know is `unknown_field`-like:
/// refused by name, so a newer mode is never quietly dropped.
fn modes_of(v: Option<&Value>, k: &str) -> Result<bool, DropError> {
    let Some(a) = v.and_then(Value::as_array) else {
        return Err(bad(k, "required array"));
    };
    let mut exec = false;
    let mut file = false;
    for m in a {
        match m.as_str() {
            Some("exec") if !exec => exec = true,
            Some("file") if !file => file = true,
            Some(other @ ("exec" | "file")) => return Err(bad(k, &format!("{other} twice"))),
            Some(other) => {
                return Err(DropError::field(
                    "unknown_field",
                    k,
                    format!("unknown field: {k} \"{}\"", other.chars().take(32).collect::<String>()),
                ))
            }
            None => return Err(bad(k, "strings only")),
        }
    }
    if !exec {
        return Err(bad(k, "must include \"exec\""));
    }
    Ok(file)
}

fn programs_of(v: Option<&Value>, k: &str) -> Result<Vec<String>, DropError> {
    let Some(a) = v.and_then(Value::as_array) else {
        return Err(bad(k, "required array"));
    };
    if a.len() > MAX_PROGRAMS {
        return Err(bad(k, &format!("at most {MAX_PROGRAMS}")));
    }
    a.iter()
        .map(|p| match p.as_str() {
            Some(s) if !s.is_empty() && s.len() <= MAX_PROGRAM_CHARS && !s.contains('\0') => Ok(s.to_string()),
            _ => Err(bad(k, &format!("program names of 1 to {MAX_PROGRAM_CHARS} characters"))),
        })
        .collect()
}

/// The clear target: `{kind: "pane" | "chat", id}`.
fn clear_target(v: Option<&Value>) -> Result<Target, DropError> {
    let Some(o) = v.and_then(Value::as_object) else {
        return Err(bad("target", "required object"));
    };
    strict(o, &["kind", "id"], "target.")?;
    let id = str_field(o, "id").map_err(|_| bad("target.id", "required string"))?;
    if id.is_empty() || id.len() > 255 {
        return Err(bad("target.id", "1 to 255 characters"));
    }
    match o.get("kind").and_then(Value::as_str) {
        Some("pane") => Ok(Target::Pane(id.to_string())),
        Some("chat") => Ok(Target::Chat(id.to_string())),
        _ => Err(bad("target.kind", "must be \"pane\" or \"chat\"")),
    }
}

/// The sealed target: `{pane}` or `{chat}`.
fn sealed_target(v: Option<&Value>) -> Result<Target, DropError> {
    let Some(o) = v.and_then(Value::as_object) else {
        return Err(bad("target", "required object"));
    };
    strict(o, &["pane", "chat"], "target.")?;
    match (
        o.get("pane").and_then(Value::as_str),
        o.get("chat").and_then(Value::as_str),
        o.len(),
    ) {
        (Some(p), None, 1) => Ok(Target::Pane(p.to_string())),
        (None, Some(c), 1) => Ok(Target::Chat(c.to_string())),
        _ => Err(bad("target", "exactly one of pane, chat")),
    }
}

/// Parse a `drop` frame (the whole object, `t` included) strictly. The id comes
/// back with the error when it could be read, so the runner can answer it.
pub fn parse_frame(obj: &Map<String, Value>) -> Result<DropFrame, (Option<String>, DropError)> {
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|i| valid_id(i))
        .map(str::to_string);
    let fail = |e: DropError| (id.clone(), e);
    strict(obj, DROP_FIELDS, "").map_err(fail)?;
    let Some(fid) = id.clone() else {
        return Err(fail(bad("id", "d_ and 8 to 62 base64url characters")));
    };
    let name = str_field(obj, "name").map_err(fail)?;
    if !valid_name(name) {
        return Err(fail(bad("name", "[A-Z_][A-Z0-9_]{0,63}")));
    }
    let policy = Policy {
        name: name.to_string(),
        target: clear_target(obj.get("target")).map_err(fail)?,
        ttl_s: ttl_of(obj.get("ttlSec"), "ttlSec").map_err(fail)?,
        uses: uses_of(obj.get("uses"), "uses").map_err(fail)?,
        file: modes_of(obj.get("modes"), "modes").map_err(fail)?,
        programs: programs_of(obj.get("programs"), "programs").map_err(fail)?,
    };
    let sealed = str_field(obj, "sealed").map_err(fail)?;
    if sealed.is_empty() || sealed.len() > MAX_SEALED_BYTES {
        return Err(fail(bad("sealed", "too large")));
    }
    Ok(DropFrame {
        id: fid,
        policy,
        sealed: sealed.to_string(),
    })
}

/// Parse the params of [`METHOD`] strictly (`DropCallParams`: `target` is
/// `{pane}` or `{chat}`, `ttl_s`), into the same [`DropFrame`] as the frame.
pub fn parse_call(obj: &Map<String, Value>) -> Result<DropFrame, DropError> {
    strict(obj, CALL_FIELDS, "")?;
    let id = str_field(obj, "id")?;
    if !valid_id(id) {
        return Err(bad("id", "d_ and 8 to 62 base64url characters"));
    }
    let name = str_field(obj, "name")?;
    if !valid_name(name) {
        return Err(bad("name", "[A-Z_][A-Z0-9_]{0,63}"));
    }
    let policy = Policy {
        name: name.to_string(),
        target: sealed_target(obj.get("target"))?,
        ttl_s: ttl_of(obj.get("ttl_s"), "ttl_s")?,
        uses: uses_of(obj.get("uses"), "uses")?,
        file: modes_of(obj.get("modes"), "modes")?,
        programs: programs_of(obj.get("programs"), "programs")?,
    };
    let sealed = str_field(obj, "sealed")?;
    if sealed.is_empty() || sealed.len() > MAX_SEALED_BYTES {
        return Err(bad("sealed", "too large"));
    }
    Ok(DropFrame {
        id: id.to_string(),
        policy,
        sealed: sealed.to_string(),
    })
}

/// Parse a `drop_revoke` frame strictly.
pub fn parse_revoke(obj: &Map<String, Value>) -> Result<String, (Option<String>, DropError)> {
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|i| valid_id(i))
        .map(str::to_string);
    strict(obj, DROP_REVOKE_FIELDS, "").map_err(|e| (id.clone(), e))?;
    id.ok_or((None, bad("id", "d_ and 8 to 62 base64url characters")))
}

/// The opened drop: its policy and value. The caller keeps the value zeroized.
pub struct Opened {
    pub policy: Policy,
    pub value: zeroize::Zeroizing<Vec<u8>>,
}

fn value_of(o: &Map<String, Value>) -> Result<zeroize::Zeroizing<Vec<u8>>, DropError> {
    let v = o
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("value", "required string"))?;
    if v.len() < MIN_VALUE_BYTES || v.len() > MAX_VALUE_BYTES {
        return Err(bad(
            "value",
            &format!("{MIN_VALUE_BYTES} to {MAX_VALUE_BYTES} bytes (shorter cannot be masked)"),
        ));
    }
    Ok(zeroize::Zeroizing::new(v.as_bytes().to_vec()))
}

fn version_1(o: &Map<String, Value>) -> Result<(), DropError> {
    if o.get("v").and_then(Value::as_u64) != Some(1) {
        return Err(bad("v", "this runner reads version 1"));
    }
    Ok(())
}

/// Read the opened sealed plaintext strictly (§10). `plain` is not kept.
pub fn parse_sealed(plain: &[u8]) -> Result<Opened, DropError> {
    let v: zeroize::Zeroizing<Vec<u8>> = zeroize::Zeroizing::new(plain.to_vec());
    let Ok(Value::Object(o)) = serde_json::from_slice::<Value>(&v) else {
        return Err(DropError::new("open_failed", "the sealed drop is not a JSON object"));
    };
    let r = (|| {
        strict(&o, SEALED_FIELDS, "sealed.")?;
        version_1(&o)?;
        let name = str_field(&o, "name")?;
        if !valid_name(name) {
            return Err(bad("name", "[A-Z_][A-Z0-9_]{0,63}"));
        }
        Ok(Opened {
            value: value_of(&o)?,
            policy: Policy {
                name: name.to_string(),
                target: sealed_target(o.get("target"))?,
                ttl_s: ttl_of(o.get("ttl_s"), "ttl_s")?,
                uses: uses_of(o.get("uses"), "uses")?,
                file: modes_of(o.get("modes"), "modes")?,
                programs: programs_of(o.get("programs"), "programs")?,
            },
        })
    })();
    scrub(o);
    r
}

/// Read an opened mask copy `{v: 1, name, value}` strictly.
pub fn parse_mask(plain: &[u8]) -> Result<(String, zeroize::Zeroizing<Vec<u8>>), DropError> {
    let Ok(Value::Object(o)) = serde_json::from_slice::<Value>(plain) else {
        return Err(DropError::new("open_failed", "the mask copy is not a JSON object"));
    };
    let r = (|| {
        strict(&o, MASK_FIELDS, "mask.")?;
        version_1(&o)?;
        let name = str_field(&o, "name")?;
        if !valid_name(name) {
            return Err(bad("name", "[A-Z_][A-Z0-9_]{0,63}"));
        }
        Ok((name.to_string(), value_of(&o)?))
    })();
    scrub(o);
    r
}

/// Overwrite the parsed value's string before it is freed (serde_json owns it).
fn scrub(mut o: Map<String, Value>) {
    if let Some(Value::String(s)) = o.get_mut("value") {
        zeroize::Zeroize::zeroize(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame() -> Value {
        json!({"t":"drop","id":"d_fixture123","name":"FIXTURE_API_KEY","target":{"kind":"pane","id":"w1:p2"},
            "ttlSec":300,"uses":"once","modes":["exec"],"programs":["gh"],"sealed":"x1.a.b.c"})
    }

    #[test]
    fn secret_drop_call_params_parse_strictly() {
        let p = json!({"id":"d_fixture123","name":"FIXTURE_API_KEY","target":{"pane":"w1:p2"},"uses":"once",
            "ttl_s":300,"modes":["exec"],"programs":["gh"],"sealed":"x1.a.b.c"});
        let f = parse_call(p.as_object().unwrap()).unwrap();
        assert_eq!(f.id, "d_fixture123");
        assert_eq!(f.policy.target, Target::Pane("w1:p2".into()));
        assert_eq!(f.policy.ttl_s, 300);
        assert_eq!(f.policy.programs, ["gh"]);
        let mut q = p.clone();
        q["asVar"] = json!("X");
        let e = parse_call(q.as_object().unwrap()).unwrap_err();
        assert_eq!((e.code, e.field.as_deref()), ("unknown_field", Some("asVar")));
        let mut q = p.clone();
        q["target"] = json!({"kind": "pane", "id": "w1:p2"});
        // The frame's `{kind, id}` is not the call's `{pane}`: refused by name.
        let e = parse_call(q.as_object().unwrap()).unwrap_err();
        assert_eq!(e.code, "unknown_field");
        assert!(e.field.unwrap().starts_with("target."));
        let mut q = p.clone();
        q["ttlSec"] = json!(300);
        assert_eq!(parse_call(q.as_object().unwrap()).unwrap_err().code, "unknown_field");
    }

    #[test]
    fn a_drop_frame_parses() {
        let f = parse_frame(frame().as_object().unwrap()).unwrap();
        assert_eq!(f.id, "d_fixture123");
        assert_eq!(f.policy.target, Target::Pane("w1:p2".into()));
        assert_eq!(f.policy.uses, Uses::Once);
        assert!(!f.policy.file);
    }

    #[test]
    fn unknown_fields_are_refused_by_name() {
        let mut v = frame();
        v["asVar"] = json!("X");
        let (id, e) = parse_frame(v.as_object().unwrap()).unwrap_err();
        assert_eq!(id.as_deref(), Some("d_fixture123"));
        assert_eq!(e.code, "unknown_field");
        assert_eq!(e.field.as_deref(), Some("asVar"));
        assert!(e.message.contains("asVar"));
        let mut v = frame();
        v["target"]["window"] = json!(1);
        assert_eq!(
            parse_frame(v.as_object().unwrap()).unwrap_err().1.field.as_deref(),
            Some("target.window")
        );
        let mut v = frame();
        v["modes"] = json!(["exec", "socket"]);
        assert_eq!(parse_frame(v.as_object().unwrap()).unwrap_err().1.code, "unknown_field");
        let plain = br#"{"v":1,"name":"K_EY","value":"0123456789","target":{"pane":"p"},"uses":"once","ttl_s":60,"modes":["exec"],"programs":[],"argv":["x"]}"#;
        assert_eq!(parse_sealed(plain).err().unwrap().field.as_deref(), Some("sealed.argv"));
        assert_eq!(
            parse_revoke(
                json!({"t":"drop_revoke","id":"d_fixture123","stop":true})
                    .as_object()
                    .unwrap()
            )
            .unwrap_err()
            .1
            .code,
            "unknown_field"
        );
    }

    #[test]
    fn bounds() {
        for (k, bad_v) in [
            ("ttlSec", json!(59)),
            ("ttlSec", json!(3601)),
            ("uses", json!("twice")),
            ("modes", json!(["file"])),
            ("name", json!("lower")),
            ("id", json!("q_fixture123")),
            ("programs", json!([""])),
        ] {
            let mut v = frame();
            v[k] = bad_v;
            let (_, e) = parse_frame(v.as_object().unwrap()).unwrap_err();
            assert_eq!(e.code, "bad_request", "{k}");
        }
        let short = br#"{"v":1,"name":"K","value":"short","target":{"pane":"p"},"uses":"once","ttl_s":60,"modes":["exec"],"programs":[]}"#;
        assert_eq!(parse_sealed(short).err().unwrap().field.as_deref(), Some("value"));
        assert!(valid_id("d_fixture123") && !valid_id("d_short") && !valid_id("d_bad/char12"));
    }
}
