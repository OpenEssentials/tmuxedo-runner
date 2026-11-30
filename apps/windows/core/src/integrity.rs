//! App integrity (windows.md §11.2, §13 WT6/WT7; the Mac's `RunnerBinary`
//! check, mac-pairing.md §6): before each launch the runner's Authenticode
//! signature is verified (`WinVerifyTrust`, `win::trust`) and its signer must
//! be the app's own signer.
//!
//! The signer is pinned on its **identity** (subject common name and
//! organisation), never a certificate thumbprint: signing certificates are
//! short-lived and renewed (WT7). Which identity fields the signing service
//! guarantees stable is D-WIN10's open question; this is the comparison the
//! answer plugs into.
//!
//! The decision is here, behind [`SignatureCheck`], so it is unit-tested on
//! any OS.

use std::path::Path;

/// Who signed a file, as the certificate says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignerIdentity {
    /// The leaf's subject common name.
    pub subject: String,
    /// The leaf's organisation (O=), when it has one.
    pub organization: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signature {
    /// A valid signature chaining to a trusted root, not revoked.
    Valid(SignerIdentity),
    /// No signature at all (a local or CI build).
    Unsigned,
    /// Signed but not acceptable: a bad digest, an untrusted root, revoked,
    /// expired without a timestamp, explicitly distrusted, unreadable.
    Invalid(String),
}

pub trait SignatureCheck {
    fn check(&self, file: &Path) -> Signature;
}

/// Whether the runner may start; `Err` is the sentence the app shows.
///
/// - a signed app runs only a runner signed by the same identity;
/// - an unsigned app (a development build) may run an unsigned runner, as the
///   Mac allows an ad-hoc runner beside an unsigned app; a signed runner beside
///   it is fine too;
/// - an invalid signature is never run, whatever the app is.
pub fn may_launch(app: &Signature, runner: &Signature) -> Result<(), String> {
    const REINSTALL: &str = "; reinstall tmuxedo";
    match (app, runner) {
        (_, Signature::Invalid(why)) => Err(format!(
            "tmuxedo-runner.exe failed its signature check: {why}{REINSTALL}"
        )),
        (Signature::Invalid(why), _) => Err(format!("this app failed its own signature check: {why}{REINSTALL}")),
        (Signature::Valid(a), Signature::Valid(r)) if same_signer(a, r) => Ok(()),
        (Signature::Valid(a), Signature::Valid(r)) => Err(format!(
            "tmuxedo-runner.exe is signed by {}, not by {}{REINSTALL}",
            r.subject, a.subject
        )),
        (Signature::Valid(_), Signature::Unsigned) => Err(format!("tmuxedo-runner.exe is not signed{REINSTALL}")),
        (Signature::Unsigned, _) => Ok(()),
    }
}

/// Same subject and organisation; case-insensitive, surrounding spaces ignored
/// (the CN is what the certificate authority validated, not a display string
/// someone types).
pub fn same_signer(a: &SignerIdentity, b: &SignerIdentity) -> bool {
    let eq = |x: &str, y: &str| x.trim().eq_ignore_ascii_case(y.trim());
    !a.subject.trim().is_empty()
        && eq(&a.subject, &b.subject)
        && match (&a.organization, &b.organization) {
            (Some(x), Some(y)) => eq(x, y),
            (None, None) => true,
            _ => false,
        }
}

/// What `WinVerifyTrust`'s answer means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Trusted; read the signer.
    Trusted,
    /// Signed and the chain is good, but revocation could not be checked
    /// (offline): accepted, as Windows itself does for a launch, so the PC
    /// works without a network. The signer is still compared.
    TrustedUnchecked,
    Unsigned,
    Invalid(String),
}

/// `WinVerifyTrust`'s result (an HRESULT) → a verdict.
pub fn classify(hr: i32) -> Verdict {
    match hr as u32 {
        0 => Verdict::Trusted,
        // CERT_E_REVOCATION_FAILURE, CRYPT_E_REVOCATION_OFFLINE
        0x800B_010E | 0x8009_2013 => Verdict::TrustedUnchecked,
        0x800B_0100 => Verdict::Unsigned, // TRUST_E_NOSIGNATURE
        0x8009_6010 => Verdict::Invalid("the file was changed after it was signed".into()), // TRUST_E_BAD_DIGEST
        0x800B_010C => Verdict::Invalid("its certificate was revoked".into()), // CERT_E_REVOKED
        0x800B_0109 => Verdict::Invalid("its certificate is not from a trusted authority".into()), // CERT_E_UNTRUSTEDROOT
        0x800B_0101 => Verdict::Invalid("its certificate expired".into()),                         // CERT_E_EXPIRED
        0x800B_0111 => Verdict::Invalid("its signer is blocked on this PC".into()), // TRUST_E_EXPLICIT_DISTRUST
        0x8009_2026 => Verdict::Invalid("this PC's policy refuses it".into()),      // CRYPT_E_SECURITY_SETTINGS
        other => Verdict::Invalid(format!("its signature does not verify (0x{other:08X})")),
    }
}

/// Check the app (once) and the runner (every launch) with `checker`.
pub fn verify_before_launch(checker: &dyn SignatureCheck, app: &Path, runner: &Path) -> Result<(), String> {
    may_launch(&checker.check(app), &checker.check(runner))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn id(s: &str, o: Option<&str>) -> SignerIdentity {
        SignerIdentity {
            subject: s.into(),
            organization: o.map(Into::into),
        }
    }

    struct Table(HashMap<PathBuf, Signature>);
    impl SignatureCheck for Table {
        fn check(&self, f: &Path) -> Signature {
            self.0
                .get(f)
                .cloned()
                .unwrap_or(Signature::Invalid("unreadable".into()))
        }
    }

    #[test]
    fn a_signed_app_runs_only_its_own_signers_runner() {
        let us = Signature::Valid(id("tmuxedo", Some("tmuxedo")));
        assert_eq!(
            may_launch(&us, &Signature::Valid(id(" TMUXEDO ", Some("tmuxedo")))),
            Ok(())
        );
        let e = may_launch(&us, &Signature::Valid(id("Someone Else", Some("tmuxedo")))).unwrap_err();
        assert!(e.contains("signed by Someone Else"), "{e}");
        assert!(may_launch(&us, &Signature::Valid(id("tmuxedo", None))).is_err());
        assert!(may_launch(&us, &Signature::Valid(id("tmuxedo", Some("Other")))).is_err());
        assert!(may_launch(&us, &Signature::Unsigned)
            .unwrap_err()
            .contains("not signed"));
    }

    #[test]
    fn a_broken_signature_never_runs() {
        let bad = Signature::Invalid("the file was changed after signing".into());
        for app in [Signature::Unsigned, Signature::Valid(id("tmuxedo", None))] {
            let e = may_launch(&app, &bad).unwrap_err();
            assert!(
                e.contains("changed after signing") && e.ends_with("reinstall tmuxedo"),
                "{e}"
            );
        }
        assert!(may_launch(&bad, &Signature::Unsigned).is_err());
    }

    #[test]
    fn a_development_build_runs_an_unsigned_runner() {
        assert_eq!(may_launch(&Signature::Unsigned, &Signature::Unsigned), Ok(()));
        assert_eq!(
            may_launch(&Signature::Unsigned, &Signature::Valid(id("x", None))),
            Ok(())
        );
        assert!(!same_signer(&id("", None), &id("", None)));
    }

    #[test]
    fn verdicts() {
        assert_eq!(classify(0), Verdict::Trusted);
        assert_eq!(classify(0x800B_0100_u32 as i32), Verdict::Unsigned);
        assert_eq!(classify(0x800B_010E_u32 as i32), Verdict::TrustedUnchecked);
        assert!(matches!(classify(0x8009_6010_u32 as i32), Verdict::Invalid(m) if m.contains("changed")));
        assert!(matches!(classify(0x8000_4005_u32 as i32), Verdict::Invalid(m) if m.contains("0x80004005")));
    }

    #[test]
    fn verify_reads_both_files() {
        let t = Table(HashMap::from([
            (PathBuf::from("app.exe"), Signature::Valid(id("tmuxedo", None))),
            (PathBuf::from("runner.exe"), Signature::Valid(id("tmuxedo", None))),
        ]));
        assert_eq!(
            verify_before_launch(&t, Path::new("app.exe"), Path::new("runner.exe")),
            Ok(())
        );
        assert!(verify_before_launch(&t, Path::new("app.exe"), Path::new("other.exe")).is_err());
    }
}
