//! `tmuxedo secret drop NAME --to <pane|chat> [--ttl 5m] …` (plan secret-drop, item api;
//! docs/design/secret-drop.md §2, §10): give a key to one pane or chat for a few minutes, reading the
//! value from stdin, so one agent can hand a key to another without either seeing it.
//!
//! The value is sealed here, on this machine, to the target runner's X25519 key (the same construction
//! and plaintext as the web sheet's `sealDrop`, `@tmuxedo/protocol/drop`), and only the ciphertext goes
//! to web (`POST /api/v1/machines/{id}/drops`, needing the token's `terminal` scope). Nothing here
//! prints, logs or keeps the value; its buffer is zeroized when the call ends.
//!
//! Built ahead of the runner's half: web lists `secret_drop` in `/api/v1/methods` features and refuses a
//! machine whose runner does not (409 `feature_missing`), and this command says so in words. It works by
//! itself once the runner lists `secret_drop`.

use super::{api, api_error, load_cli_config, machines, resolve_machine, CliConfig};
use crate::secrets::seal;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{IsTerminal, Read};
use zeroize::Zeroizing;

pub const SECRET_DROP_FEATURE: &str = "secret_drop";
pub const SECRET_DROP_FILE_FEATURE: &str = "secret_drop_file";
pub const MIN_VALUE_BYTES: usize = 8;
pub const MAX_VALUE_BYTES: usize = 8 * 1024;
pub const DEFAULT_TTL_S: u32 = 5 * 60;
pub const MIN_TTL_S: u32 = 60;
pub const MAX_TTL_S: u32 = 60 * 60;
pub const MAX_PROGRAMS: usize = 16;

const USAGE: &str = "usage: tmuxedo secret drop NAME --to <pane-id | pane:ID | chat:ID> [--ttl 5m] [--once | --until-expiry] [--file] [--program P]… [--machine M] < value";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Pane(String),
    Chat(String),
}

impl Target {
    fn kind(&self) -> &'static str {
        match self {
            Target::Pane(_) => "pane",
            Target::Chat(_) => "chat",
        }
    }
    fn id(&self) -> &str {
        match self {
            Target::Pane(s) | Target::Chat(s) => s,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropArgs {
    pub name: String,
    pub target: Target,
    pub ttl_s: u32,
    /// `once` or `until_expiry`.
    pub uses: &'static str,
    pub file: bool,
    pub programs: Vec<String>,
    pub machine: Option<String>,
}

/// `5m`, `90s`, `1h`, or plain seconds → seconds, within 1 to 60 minutes.
pub fn parse_ttl(s: &str) -> Result<u32, String> {
    let (num, mul) = match s.as_bytes().last() {
        Some(b's') => (&s[..s.len() - 1], 1),
        Some(b'm') => (&s[..s.len() - 1], 60),
        Some(b'h') => (&s[..s.len() - 1], 3600),
        _ => (s, 1),
    };
    let n: u32 = num
        .parse()
        .map_err(|_| format!("--ttl {s}: a duration like 5m, 90s or 1h"))?;
    let t = n.checked_mul(mul).ok_or_else(|| format!("--ttl {s}: too long"))?;
    if !(MIN_TTL_S..=MAX_TTL_S).contains(&t) {
        return Err(format!("--ttl {s}: a drop lasts 1 to 60 minutes"));
    }
    Ok(t)
}

/// `pane:ID`, `chat:ID`, or a bare pane id.
pub fn parse_target(s: &str) -> Result<Target, String> {
    let t = match s.split_once(':') {
        Some(("chat", id)) => Target::Chat(id.to_string()),
        Some(("pane", id)) => Target::Pane(id.to_string()),
        _ => Target::Pane(s.to_string()),
    };
    if t.id().is_empty() || t.id().len() > 255 {
        return Err(format!("--to {s}: a pane id, pane:ID or chat:ID"));
    }
    Ok(t)
}

/// `[A-Z_][A-Z0-9_]{0,63}`: an env var name.
pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_uppercase() || b[0] == b'_')
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// A program entry: a bare name (`gh`) or an absolute path; as `validProgram` in drop.ts.
pub fn valid_program(p: &str) -> bool {
    if p.is_empty() || p.len() > 512 || p.trim() != p {
        return false;
    }
    if p.chars().any(|c| "\0\n\r;|&$`<>*?\"'".contains(c)) {
        return false;
    }
    let b = p.as_bytes();
    if p.starts_with('/') || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\') {
        return true;
    }
    p.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
}

pub fn parse_args(args: &[String]) -> Result<DropArgs, String> {
    let mut name = None;
    let mut target = None;
    let mut ttl_s = DEFAULT_TTL_S;
    let mut uses = "once";
    let mut file = false;
    let mut programs: Vec<String> = vec![];
    let mut machine = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
        };
        match a.as_str() {
            "--to" => target = Some(parse_target(&val("--to")?)?),
            "--ttl" => ttl_s = parse_ttl(&val("--ttl")?)?,
            "--once" => uses = "once",
            "--until-expiry" => uses = "until_expiry",
            "--file" => file = true,
            "--program" => {
                for p in val("--program")?.split(',').filter(|p| !p.is_empty()) {
                    if !valid_program(p) {
                        return Err(format!("--program {p}: a program name (gh) or an absolute path"));
                    }
                    if !programs.iter().any(|x| x == p) {
                        programs.push(p.to_string());
                    }
                }
            }
            "--machine" => machine = Some(val("--machine")?),
            s if s.starts_with('-') => return Err(format!("unknown option {s}\n{USAGE}")),
            s if name.is_none() => name = Some(s.to_string()),
            s => return Err(format!("unexpected {s}\n{USAGE}")),
        }
    }
    let name = name.ok_or(USAGE)?;
    if !valid_name(&name) {
        return Err(format!(
            "{name}: a name is capital letters, digits and _, not starting with a digit (like OPENAI_API_KEY), at most 64"
        ));
    }
    if programs.len() > MAX_PROGRAMS {
        return Err(format!("at most {MAX_PROGRAMS} programs"));
    }
    let target = target.ok_or_else(|| format!("--to is required\n{USAGE}"))?;
    Ok(DropArgs {
        name,
        target,
        ttl_s,
        uses,
        file,
        programs,
        machine,
    })
}

/// The value from stdin: one trailing newline (`echo`, a heredoc) is not part of it.
pub fn read_value(input: impl Read) -> Result<Zeroizing<String>, String> {
    let mut buf = Zeroizing::new(Vec::with_capacity(256));
    input
        .take((MAX_VALUE_BYTES + 3) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("reading the key from stdin: {e}"))?;
    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    if buf.len() < MIN_VALUE_BYTES {
        return Err(format!(
            "a key is at least {MIN_VALUE_BYTES} bytes: anything shorter cannot be hidden from the output"
        ));
    }
    if buf.len() > MAX_VALUE_BYTES {
        return Err("a key is at most 8 KiB".into());
    }
    let s = std::str::from_utf8(&buf).map_err(|_| "the key is not UTF-8 text")?;
    Ok(Zeroizing::new(s.to_string()))
}

#[derive(Serialize)]
struct PlainTarget<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pane: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat: Option<&'a str>,
}

/// The sealed drop's plaintext, field for field as drop.ts `dropPlaintext` writes it.
#[derive(Serialize)]
struct Plain<'a> {
    v: u8,
    name: &'a str,
    value: &'a str,
    target: PlainTarget<'a>,
    uses: &'a str,
    ttl_s: u32,
    modes: &'a [&'a str],
    programs: &'a [String],
}

#[derive(Serialize)]
struct MaskPlain<'a> {
    v: u8,
    name: &'a str,
    value: &'a str,
}

pub fn modes(a: &DropArgs) -> &'static [&'static str] {
    if a.file {
        &["exec", "file"]
    } else {
        &["exec"]
    }
}

pub fn drop_plaintext(a: &DropArgs, value: &str) -> Zeroizing<String> {
    let target = match &a.target {
        Target::Pane(p) => PlainTarget {
            pane: Some(p),
            chat: None,
        },
        Target::Chat(c) => PlainTarget {
            pane: None,
            chat: Some(c),
        },
    };
    let p = Plain {
        v: 1,
        name: &a.name,
        value,
        target,
        uses: a.uses,
        ttl_s: a.ttl_s,
        modes: modes(a),
        programs: &a.programs,
    };
    Zeroizing::new(serde_json::to_string(&p).expect("plain json"))
}

pub fn drop_mask_plaintext(name: &str, value: &str) -> Zeroizing<String> {
    Zeroizing::new(serde_json::to_string(&MaskPlain { v: 1, name, value }).expect("mask json"))
}

/// A fresh drop id: `d_` + 24 base64url characters (18 random bytes), as `newDropId`.
pub fn new_drop_id() -> Result<String, String> {
    let mut b = [0u8; 18];
    getrandom::getrandom(&mut b).map_err(|e| e.to_string())?;
    Ok(format!("d_{}", B64.encode(b)))
}

/// SHA-256 of the 32 raw key bytes, first 8 bytes in hex, groups of four (`3f9a 01bc 77de 4410`).
pub fn key_fingerprint(public_b64: &str) -> Option<String> {
    let raw = B64.decode(public_b64).ok().filter(|k| k.len() == 32)?;
    let h = Sha256::digest(&raw);
    let hex: String = h[..8].iter().map(|b| format!("{b:02x}")).collect();
    Some(
        hex.as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// The POST body (§10): the policy in clear, both sealed blobs, the key they were sealed to.
pub fn request_body(machine_id: &str, public_key: &str, id: &str, a: &DropArgs, value: &str) -> Result<Value, String> {
    let sealed = seal::seal(
        public_key,
        drop_plaintext(a, value).as_bytes(),
        &seal::drop_context(machine_id, id),
    )?;
    let mask = seal::seal(
        public_key,
        drop_mask_plaintext(&a.name, value).as_bytes(),
        &seal::drop_mask_context(machine_id, id),
    )?;
    Ok(json!({
        "id": id,
        "name": a.name,
        "target": {"kind": a.target.kind(), "id": a.target.id()},
        "ttlSec": a.ttl_s,
        "uses": a.uses,
        "modes": modes(a),
        "programs": a.programs,
        "sealed": sealed,
        "maskSealed": mask,
        "publicKey": public_key,
    }))
}

/// A refusal in words (codes from secret-drop.md §2, §6).
pub fn problem(code: &str, message: &str, machine: &str) -> String {
    match code {
        "feature_missing" => format!("{machine}'s tmuxedo cannot take keys yet; update its runner and try again"),
        "key_changed" => format!("{machine}'s key changed while sealing; run the command again"),
        "machine_offline" | "offline" => {
            format!("{machine} is offline; a key is only given to a machine that is online now")
        }
        "target_gone" => "that pane or chat is gone".into(),
        "no_key" => format!("{machine} has no key to seal to yet; it makes one when it connects"),
        "insufficient_scope" => "this CLI's token lacks the terminal scope; run `tmuxedo login` again".into(),
        _ if message.is_empty() => format!("the key was not given ({code})"),
        _ => message.to_string(),
    }
}

fn code_of(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

/// Which machine: `--machine` (name or id), else the one this runner is.
fn machine_of(cfg: &CliConfig, want: Option<&str>) -> Result<(String, String), String> {
    if let Some(w) = want {
        let m = resolve_machine(&machines(cfg)?, w)?;
        return Ok((
            m["id"].as_str().unwrap_or("").to_string(),
            m["name"].as_str().unwrap_or(w).to_string(),
        ));
    }
    let r = super::call_local("runner.machine", json!({}))
        .map_err(|e| format!("{e}; pass --machine NAME when this machine runs no tmuxedo"))?;
    let id = r["result"]["machine_id"].as_str().unwrap_or("");
    if id.is_empty() {
        return Err("this machine's runner is not connected yet; pass --machine NAME".into());
    }
    Ok((id.to_string(), "this machine".into()))
}

fn give(a: &DropArgs) -> Result<(), String> {
    if std::io::stdin().is_terminal() {
        return Err(format!(
            "pipe the key in, so it never shows on a screen: e.g. `pbpaste | tmuxedo secret drop {} --to …`",
            a.name
        ));
    }
    let value = read_value(std::io::stdin().lock())?;
    let cfg = load_cli_config()?;
    // The server first: one without drops says so before anything is sealed.
    let (code, v) = api(&cfg, "GET", "/api/v1/methods", None)?;
    if code != 200 {
        return Err(format!("methods ({code}): {}", api_error(&v)));
    }
    let has = |f: &str| {
        v["result"]["features"]
            .as_array()
            .is_some_and(|l| l.iter().any(|x| x == f))
    };
    if !has(SECRET_DROP_FEATURE) {
        return Err("this tmuxedo server cannot take keys yet (no secret_drop)".into());
    }
    if a.file && !has(SECRET_DROP_FILE_FEATURE) {
        return Err("this tmuxedo server cannot give keys as files yet (no secret_drop_file)".into());
    }
    let (mid, mname) = machine_of(&cfg, a.machine.as_deref())?;
    let base = format!("/api/v1/machines/{}", urlencode(&mid));
    let (code, k) = api(&cfg, "GET", &format!("{base}/seal-key"), None)?;
    if code != 200 {
        return Err(problem(code_of(&k), &api_error(&k), &mname));
    }
    let public = k["result"]["publicKey"].as_str().unwrap_or("").to_string();
    let fp = key_fingerprint(&public).ok_or("the machine's key looks wrong, so nothing was sent")?;
    let id = new_drop_id()?;
    let body = request_body(&mid, &public, &id, a, &value)?;
    drop(value);
    let (code, r) = api(&cfg, "POST", &format!("{base}/drops"), Some(body))?;
    if code != 201 && code != 200 {
        return Err(problem(code_of(&r), &api_error(&r), &mname));
    }
    let d = &r["result"]["drop"];
    let mins = a.ttl_s.div_ceil(60);
    let how = if a.uses == "once" {
        "one use"
    } else {
        "any number of uses"
    };
    println!(
        "Gave {} to {} {} on {mname} for {mins} min ({how}); it is used with `tmuxedo secret exec --drop {} -- <cmd>`.",
        a.name,
        a.target.kind(),
        a.target.id(),
        a.name
    );
    println!("Sealed to key {fp}; drop {}.", d["id"].as_str().unwrap_or(&id));
    Ok(())
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn run(args: &[String]) -> i32 {
    let a = match parse_args(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("tmuxedo: {e}");
            return 2;
        }
    };
    match give(&a) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("tmuxedo secret drop: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_the_command_proof_secret_drop_api() {
        // proof:secret-drop/api
        let a = parse_args(&s(&["OPENAI_API_KEY", "--to", "w1:p2", "--ttl", "10m"])).unwrap();
        assert_eq!(a.target, Target::Pane("w1:p2".into()));
        assert_eq!((a.ttl_s, a.uses, a.file), (600, "once", false));
        let a = parse_args(&s(&[
            "K_1",
            "--to",
            "chat:abcdefgh12",
            "--until-expiry",
            "--file",
            "--program",
            "gh,/usr/bin/curl",
            "--program",
            "gh",
        ]))
        .unwrap();
        assert_eq!(a.target, Target::Chat("abcdefgh12".into()));
        assert_eq!(a.uses, "until_expiry");
        assert_eq!(a.programs, vec!["gh", "/usr/bin/curl"]);
        assert_eq!(modes(&a), &["exec", "file"]);
        assert_eq!(
            parse_args(&s(&["K", "--to", "pane:w1:p2"])).unwrap().target,
            Target::Pane("w1:p2".into())
        );
        for bad in [
            &["lower", "--to", "p"][..],
            &["K", "--ttl", "5m"][..],
            &["K", "--to", "p", "--ttl", "30s"][..],
            &["K", "--to", "p", "--ttl", "2h"][..],
            &["K", "--to", "p", "--program", "sh -c"][..],
            &["K", "--to", "p", "--bogus"][..],
            &["K", "--to", "chat:"][..],
        ] {
            assert!(parse_args(&s(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn ttl_and_names() {
        assert_eq!(parse_ttl("5m"), Ok(300));
        assert_eq!(parse_ttl("90s"), Ok(90));
        assert_eq!(parse_ttl("1h"), Ok(3600));
        assert_eq!(parse_ttl("120"), Ok(120));
        assert!(parse_ttl("59s").is_err() && parse_ttl("61m").is_err() && parse_ttl("x").is_err());
        assert!(
            valid_name("OPENAI_API_KEY")
                && valid_name("_X")
                && !valid_name("1X")
                && !valid_name("a")
                && !valid_name(&"A".repeat(65))
        );
    }

    #[test]
    fn reads_the_value_without_its_newline() {
        assert_eq!(read_value(&b"sk-0123456789\n"[..]).unwrap().as_str(), "sk-0123456789");
        assert_eq!(read_value(&b"sk-0123456789\r\n"[..]).unwrap().as_str(), "sk-0123456789");
        assert_eq!(read_value(&b"line1\nline2\n"[..]).unwrap().as_str(), "line1\nline2");
        assert!(read_value(&b"short\n"[..]).is_err());
        assert!(read_value(&vec![b'a'; MAX_VALUE_BYTES + 1][..]).is_err());
        assert!(read_value(&[0xff; 16][..]).is_err());
    }

    /// The plaintext is byte for byte what the web sheet seals (fixtures/secrets.json `drop-client`), the
    /// body names the value nowhere in clear, and both blobs open on the runner under their own context.
    #[test]
    fn seals_like_the_web_sheet_and_never_sends_the_value_proof_secret_drop_api() {
        // proof:secret-drop/api
        let f: Value = serde_json::from_str(
            &std::fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../packages/protocol/fixtures/secrets.json"
            ))
            .unwrap(),
        )
        .unwrap();
        let vec_of = |n: &str| {
            f["vectors"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == n)
                .unwrap()
                .clone()
        };
        let a = DropArgs {
            name: "FIXTURE_API_KEY".into(),
            target: Target::Pane("w1:p2".into()),
            ttl_s: 300,
            uses: "once",
            file: false,
            programs: vec!["gh".into(), "/usr/bin/curl".into()],
            machine: None,
        };
        let value = "fake-drop-value-0123456789";
        assert_eq!(
            drop_plaintext(&a, value).as_str(),
            vec_of("drop-client")["plain"].as_str().unwrap()
        );
        assert_eq!(
            drop_mask_plaintext(&a.name, value).as_str(),
            vec_of("drop-mask-client")["plain"].as_str().unwrap()
        );
        assert_eq!(
            seal::drop_context("m-fixture", "d_fixture123"),
            vec_of("drop-client")["context"].as_str().unwrap()
        );
        assert_eq!(
            seal::drop_mask_context("m-fixture", "d_fixture123"),
            vec_of("drop-mask-client")["context"].as_str().unwrap()
        );

        let k = seal::RunnerKey::from_b64(f["runnerPrivate"].as_str().unwrap()).unwrap();
        let id = new_drop_id().unwrap();
        assert!(id.starts_with("d_") && id.len() == 26);
        let body = request_body("m1", &k.public_b64(), &id, &a, value).unwrap();
        assert!(!body.to_string().contains(value), "the value is in the body in clear");
        let opened = k
            .open(body["sealed"].as_str().unwrap(), &seal::drop_context("m1", &id))
            .unwrap();
        assert_eq!(opened.as_slice(), drop_plaintext(&a, value).as_bytes());
        assert!(k
            .open(body["sealed"].as_str().unwrap(), &seal::drop_context("m2", &id))
            .is_err());
        let mask = k
            .open(
                body["maskSealed"].as_str().unwrap(),
                &seal::drop_mask_context("m1", &id),
            )
            .unwrap();
        assert_eq!(mask.as_slice(), drop_mask_plaintext(&a.name, value).as_bytes());
        assert_eq!(body["target"], json!({"kind": "pane", "id": "w1:p2"}));
        assert_eq!(body["modes"], json!(["exec"]));
        assert_eq!(body["ttlSec"], 300);
    }

    #[test]
    fn fingerprint_matches_the_sheet() {
        // 32 zero bytes: sha256 = 66687aadf862bd776c8fc18b8e9f8e20…
        assert_eq!(
            key_fingerprint(&B64.encode([0u8; 32])).as_deref(),
            Some("6668 7aad f862 bd77")
        );
        assert_eq!(key_fingerprint("short"), None);
    }

    #[test]
    fn refusals_in_words() {
        assert!(problem("feature_missing", "", "box").contains("cannot take keys yet"));
        assert!(problem("machine_offline", "", "box").contains("offline"));
        assert_eq!(problem("other", "web said so", "box"), "web said so");
    }
}
