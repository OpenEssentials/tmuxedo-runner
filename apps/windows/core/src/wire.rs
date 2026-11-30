//! The app's end of the runner's signer (docs/design/mac-pairing.md §3.2,
//! windows.md §11.2): the runner inherits one end of a pipe as
//! `TMUXEDO_SIGNER_HANDLE` and sends one JSON line per request.
//!
//!   → `{"op":"sign","input":"<standard base64>"}`
//!   ← `{"sig":"<base64url DER>"}` or `{"error":"<why>"}`
//!
//! The app signs ONLY a runner proof (`tmuxedo-runner-proof-v1\n<nonce>\n<lookup>`)
//! naming THIS machine's own token, with a nonce shaped like the gateway's, so
//! the pipe is not a general signing oracle even for a compromised runner.
//! `confirm` / `confirm_poll` go to the [`ConfirmBroker`] when confirm on
//! this PC is on (crate::confirm); without one they are refused and the runner
//! fails closed (denies). The ssh-agent's `ssh_create` / `ssh_sign` go to the
//! PC's own SSH keys ([`SshKeys`], TPM-held) when the app serves them.

use crate::b64;
use crate::confirm::ConfirmBroker;
use crate::key::MachineKey;
use crate::signing::RUNNER_PROOF;
use crate::sshkeys::SshKeys;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

/// A request line longer than this is dropped (the runner sends ~150 bytes).
pub const MAX_LINE: usize = 64 * 1024;

/// Whether `input` is a runner proof naming `own_lookup`, as the Mac's `SignerPolicy.allows`.
pub fn allows(input: &[u8], own_lookup: &str) -> bool {
    let Ok(text) = std::str::from_utf8(input) else {
        return false;
    };
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() != 3 || lines[0] != RUNNER_PROOF || own_lookup.is_empty() || lines[2] != own_lookup {
        return false;
    }
    let nonce = lines[1];
    (16..=128).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// What one answer was, for the dashboard's "signed N proofs".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Signed,
    /// A `sign` request that was refused.
    Refused,
    /// Anything else (a bad line, an unknown op).
    Other,
}

/// One request line → one answer line (no newline).
pub fn answer(line: &str, key: &dyn MachineKey, own_lookup: &str) -> (String, Outcome) {
    answer_with(line, key, own_lookup, Services::default())
}

/// What the signer serves besides runner proofs.
#[derive(Clone, Copy, Default)]
pub struct Services<'a> {
    /// Confirm on this PC (on when the setting is).
    pub confirm: Option<&'a ConfirmBroker>,
    /// The ssh-agent's keys.
    pub ssh: Option<&'a SshKeys>,
}

/// [`answer`], with the confirm broker when confirm on this PC is on and the SSH keys.
pub fn answer_with(line: &str, key: &dyn MachineKey, own_lookup: &str, services: Services<'_>) -> (String, Outcome) {
    let confirm = services.confirm;
    let err = |e: &str, o: Outcome| (json!({ "error": e }).to_string(), o);
    let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
        return err("bad request", Outcome::Other);
    };
    match (req.get("op").and_then(Value::as_str), confirm) {
        (Some("sign"), _) => {}
        (Some("confirm"), Some(b)) => {
            let (Some(pane), Some(what)) = (req["pane"].as_str(), req["what"].as_str()) else {
                return err("bad request", Outcome::Other);
            };
            return match b.ask(pane, what, req["timeout"].as_u64().unwrap_or(30)) {
                Ok(t) => (json!({ "ticket": t }).to_string(), Outcome::Other),
                Err(e) => err(e, Outcome::Other),
            };
        }
        (Some("confirm_poll"), Some(b)) => {
            let Some(t) = req["ticket"].as_str() else {
                return err("bad request", Outcome::Other);
            };
            return (json!({ "state": b.poll(t).as_str() }).to_string(), Outcome::Other);
        }
        (Some("confirm") | Some("confirm_poll"), None) => return err("confirm on this PC is off", Outcome::Other),
        (Some("ssh_create") | Some("ssh_sign"), _) => {
            return match services.ssh {
                Some(k) => (k.answer(&req), Outcome::Other),
                None => err("this PC holds no SSH keys", Outcome::Other),
            };
        }
        _ => return err("bad request", Outcome::Other),
    }
    let Some(input) = req.get("input").and_then(Value::as_str).and_then(b64::from_std) else {
        return err("bad request", Outcome::Refused);
    };
    if !allows(&input, own_lookup) {
        return err("not a runner proof for this machine", Outcome::Refused);
    }
    match key.sign(&input) {
        Ok(sig) => (json!({ "sig": b64::url(&sig) }).to_string(), Outcome::Signed),
        Err(_) => err("the key could not sign", Outcome::Refused),
    }
}

/// Serve one connection: read lines, answer each, until EOF or a write fails.
/// A line over [`MAX_LINE`] is answered as a bad request and skipped.
pub fn serve<R: BufRead, W: Write>(
    mut r: R,
    mut w: W,
    key: &dyn MachineKey,
    own_lookup: &str,
    services: Services<'_>,
    mut on_answer: impl FnMut(Outcome),
) -> io::Result<()> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = read_line_capped(&mut r, &mut buf)?;
        if n == 0 {
            return Ok(());
        }
        let (out, outcome) = match std::str::from_utf8(&buf) {
            Ok(_) if buf.len() > MAX_LINE => (json!({ "error": "bad request" }).to_string(), Outcome::Other),
            Ok(line) => answer_with(line, key, own_lookup, services),
            Err(_) => (json!({ "error": "bad request" }).to_string(), Outcome::Other),
        };
        on_answer(outcome);
        w.write_all(out.as_bytes())?;
        w.write_all(b"\n")?;
        w.flush()?;
    }
}

/// One line (without its newline); bytes past `MAX_LINE + 1` are read and dropped.
fn read_line_capped<R: BufRead>(r: &mut R, out: &mut Vec<u8>) -> io::Result<usize> {
    let mut total = 0;
    loop {
        let avail = r.fill_buf()?;
        if avail.is_empty() {
            return Ok(total);
        }
        let (take, done) = match avail.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (avail.len(), false),
        };
        let room = (MAX_LINE + 1).saturating_sub(out.len());
        let body = if done { &avail[..take - 1] } else { &avail[..take] };
        out.extend_from_slice(&body[..body.len().min(room)]);
        r.consume(take);
        total += take;
        if done {
            return Ok(total);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::test_key::{verify_der, TestKey};
    use crate::key::KeyStorage;
    use crate::signing;
    use std::io::Cursor;

    const LOOKUP: &str = "LkUp0123";
    const NONCE: &str = "abcdefghijklmnopqrstuvwxyz012345678901234_-";

    fn req(input: &str) -> String {
        json!({ "op": "sign", "input": b64::std(input.as_bytes()) }).to_string()
    }

    #[test]
    fn signs_only_a_runner_proof_naming_its_own_token() {
        let k = TestKey::new(KeyStorage::Hardware);
        let proof = signing::runner_proof(NONCE, LOOKUP);
        let (out, o) = answer(&req(&proof), &k, LOOKUP);
        assert_eq!(o, Outcome::Signed);
        let v: Value = serde_json::from_str(&out).unwrap();
        let sig = b64::from_url(v["sig"].as_str().unwrap()).unwrap();
        assert!(verify_der(&k.verifying(), proof.as_bytes(), &sig));
        // The runner's own check of the answer: base64url, at most 200 characters.
        assert!(v["sig"].as_str().unwrap().len() <= 200);

        for bad in [
            signing::runner_proof(NONCE, "SomeoneElse"),
            signing::runner_proof("short", LOOKUP),
            signing::runner_proof(&"a".repeat(129), LOOKUP),
            signing::runner_proof("has space in the nonce...", LOOKUP),
            format!("{}\n{NONCE}\n{LOOKUP}\n", signing::RUNNER_PROOF),
            format!("tmuxedo-runner-proof-v2\n{NONCE}\n{LOOKUP}"),
            signing::start("fp", "PC"),
            signing::unpair(LOOKUP, 1),
            signing::poll("p", 1),
            String::new(),
        ] {
            let (out, o) = answer(&req(&bad), &k, LOOKUP);
            assert_eq!(o, Outcome::Refused, "{bad:?}");
            assert_eq!(out, r#"{"error":"not a runner proof for this machine"}"#);
        }
        // No token (not paired): nothing is signed.
        assert_eq!(answer(&req(&proof), &k, "").1, Outcome::Refused);
    }

    #[test]
    fn bad_lines_and_other_ops() {
        let k = TestKey::new(KeyStorage::Hardware);
        for line in ["", "nonsense", "{}", r#"{"op":3}"#, "[]"] {
            let (out, o) = answer(line, &k, LOOKUP);
            assert_eq!(o, Outcome::Other, "{line:?}");
            assert_eq!(out, r#"{"error":"bad request"}"#);
        }
        assert_eq!(
            answer(r#"{"op":"ssh_sign","keyId":"k","data":"AA=="}"#, &k, LOOKUP).0,
            r#"{"error":"this PC holds no SSH keys"}"#
        );
        assert_eq!(answer(r#"{"op":"sign","input":"%%%"}"#, &k, LOOKUP).1, Outcome::Refused);
        assert_eq!(answer(r#"{"op":"sign"}"#, &k, LOOKUP).1, Outcome::Refused);
        assert!(
            answer(r#"{"op":"confirm","pane":"p","what":"w","timeout":5}"#, &k, LOOKUP)
                .0
                .contains("error")
        );
    }

    #[test]
    fn confirm_goes_to_the_broker_when_on() {
        use crate::confirm::ConfirmBroker;
        let k = TestKey::new(KeyStorage::Hardware);
        let b = ConfirmBroker::new(|| 1_000, || "t1".into(), || {});
        fn with(b: &ConfirmBroker) -> Services<'_> {
            Services {
                confirm: Some(b),
                ssh: None,
            }
        }
        let ask = r#"{"op":"confirm","pane":"w1:p1","what":"typing","timeout":30}"#;
        assert_eq!(answer_with(ask, &k, LOOKUP, with(&b)).0, r#"{"ticket":"t1"}"#);
        let poll = r#"{"op":"confirm_poll","ticket":"t1"}"#;
        assert_eq!(answer_with(poll, &k, LOOKUP, with(&b)).0, r#"{"state":"pending"}"#);
        b.answer("t1", false);
        assert_eq!(answer_with(poll, &k, LOOKUP, with(&b)).0, r#"{"state":"deny"}"#);
        assert!(answer_with(r#"{"op":"confirm"}"#, &k, LOOKUP, with(&b))
            .0
            .contains("bad request"));
        assert!(answer_with(r#"{"op":"confirm_poll"}"#, &k, LOOKUP, with(&b))
            .0
            .contains("bad request"));
        // The broker never signs anything.
        assert_eq!(answer_with(ask, &k, LOOKUP, with(&b)).1, Outcome::Other);
    }

    #[test]
    fn ssh_ops_go_to_the_keys_and_never_sign_proofs() {
        use crate::key::memory::MemoryProvider;
        use crate::key::{KeyProvider, KeyStore};
        let k = TestKey::new(KeyStorage::Hardware);
        let keys = std::sync::Arc::default();
        let ssh = SshKeys::new(move |name: &str| {
            let p = |storage| -> Box<dyn KeyProvider> {
                Box::new(MemoryProvider {
                    storage,
                    unavailable: None,
                    make: move || Box::new(TestKey::new(storage)) as Box<dyn MachineKey>,
                    keys: std::sync::Arc::clone(&keys),
                })
            };
            KeyStore::new(p(KeyStorage::Hardware), p(KeyStorage::Software)).with_name(name)
        });
        let svc = Services {
            confirm: None,
            ssh: Some(&ssh),
        };
        let (out, o) = answer_with(r#"{"op":"ssh_create","keyId":"k1"}"#, &k, LOOKUP, svc);
        assert_eq!(o, Outcome::Other);
        assert!(out.contains("ecdsa-sha2-nistp256 "), "{out}");
        let (out, _) = answer_with(r#"{"op":"ssh_sign","keyId":"k1","data":"aGk="}"#, &k, LOOKUP, svc);
        assert!(out.starts_with(r#"{"sig":""#), "{out}");
        // A proof for another token is still refused with the keys served.
        let bad = signing::runner_proof(NONCE, "SomeoneElse");
        assert_eq!(answer_with(&req(&bad), &k, LOOKUP, svc).1, Outcome::Refused);
    }

    #[test]
    fn serves_one_line_each_way_until_eof() {
        let k = TestKey::new(KeyStorage::Hardware);
        let proof = signing::runner_proof(NONCE, LOOKUP);
        let input = format!("{}\nnot json\n{}\n{}", req(&proof), req("evil"), req(&proof));
        let mut out = Vec::new();
        let mut seen = Vec::new();
        serve(Cursor::new(input), &mut out, &k, LOOKUP, Services::default(), |o| {
            seen.push(o)
        })
        .unwrap();
        assert_eq!(
            seen,
            vec![Outcome::Signed, Outcome::Other, Outcome::Refused, Outcome::Signed]
        );
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].starts_with(r#"{"sig":""#));
        assert!(lines[1].contains("bad request"));
        assert!(lines[2].contains("not a runner proof"));
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn an_endless_line_is_dropped_not_buffered() {
        let k = TestKey::new(KeyStorage::Hardware);
        let proof = signing::runner_proof(NONCE, LOOKUP);
        let input = format!("{}\n{}\n", "x".repeat(MAX_LINE * 3), req(&proof));
        let mut out = Vec::new();
        let mut seen = Vec::new();
        serve(Cursor::new(input), &mut out, &k, LOOKUP, Services::default(), |o| {
            seen.push(o)
        })
        .unwrap();
        assert_eq!(seen, vec![Outcome::Other, Outcome::Signed]);
    }
}
