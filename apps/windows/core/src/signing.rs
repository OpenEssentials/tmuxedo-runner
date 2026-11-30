//! What the machine key signs (docs/design/mac-pairing.md §2, §3, §5): the
//! same domain-separated inputs as the Mac app (`SigningInput` there,
//! `web/src/lib/pair.ts` on the server).

pub const START: &str = "tmuxedo-pair-start-v1";
pub const POLL: &str = "tmuxedo-pair-poll-v1";
pub const PUSH: &str = "tmuxedo-push-v1";
pub const UNPAIR: &str = "tmuxedo-unpair-v1";
pub const RUNNER_PROOF: &str = "tmuxedo-runner-proof-v1";

pub fn start(fingerprint: &str, device_name: &str) -> String {
    format!("{START}\n{fingerprint}\n{device_name}")
}

pub fn poll(pairing_id: &str, ts_ms: i64) -> String {
    format!("{POLL}\n{pairing_id}\n{ts_ms}")
}

pub fn unpair(lookup: &str, ts_ms: i64) -> String {
    format!("{UNPAIR}\n{lookup}\n{ts_ms}")
}

pub fn runner_proof(nonce: &str, lookup: &str) -> String {
    format!("{RUNNER_PROOF}\n{nonce}\n{lookup}")
}

/// The token's public lookup half (`tmr.<lookup>.<secret>`; `amr.` is the
/// legacy prefix), as the Mac's `runnerTokenLookup`.
pub fn token_lookup(token: &str) -> Option<&str> {
    let mut parts = token.split('.');
    let (prefix, lookup, secret) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || lookup.is_empty() || secret.is_empty() || !matches!(prefix, "tmr" | "amr") {
        return None;
    }
    Some(lookup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_match_the_server_and_the_mac() {
        assert_eq!(start("fp", "My PC"), "tmuxedo-pair-start-v1\nfp\nMy PC");
        assert_eq!(poll("p1", 1_700_000_000_000), "tmuxedo-pair-poll-v1\np1\n1700000000000");
        assert_eq!(unpair("lk", 5), "tmuxedo-unpair-v1\nlk\n5");
        assert_eq!(runner_proof("n0nce", "lk"), "tmuxedo-runner-proof-v1\nn0nce\nlk");
    }

    #[test]
    fn lookups() {
        assert_eq!(token_lookup("tmr.abc.def"), Some("abc"));
        assert_eq!(token_lookup("amr.abc.def"), Some("abc"));
        for bad in ["", "tmr", "tmr.abc", "tmr..def", "tmr.abc.", "xyz.abc.def", "tmr.a.b.c"] {
            assert_eq!(token_lookup(bad), None, "{bad:?}");
        }
    }
}
