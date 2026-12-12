//! The TLS trust every outbound connection shares: the webpki roots (the
//! public CAs Mozilla trusts) plus, for a self-hosted instance on a private CA
//! (an internal domain, Caddy `tls internal`), the PEM certificates in one
//! extra file.
//!
//! That file is `TMUXEDO_CA_FILE` when set, else `ca_file` in `runner.toml`
//! (written at enrolment from `--ca-file` / `TMUXEDO_CA_FILE`, so the
//! systemd / launchd service trusts it without any environment). The gateway
//! WebSocket (tokio-tungstenite) and every HTTPS call (ureq) use the one
//! [`client_config`].
//!
//! An extra CA adds trust; it never removes the public roots.

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// The environment variable naming the extra CA file.
pub const CA_ENV: &str = "TMUXEDO_CA_FILE";

/// The PEM certificates in `path`. A missing, unreadable or empty file is an
/// error: a runner told to trust a CA must not quietly trust only the public
/// roots.
pub fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("CA file {}: {e}", path.display()))?;
    let certs = CertificateDer::pem_slice_iter(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("CA file {}: not PEM certificates: {e}", path.display()))?;
    if certs.is_empty() {
        return Err(format!("CA file {}: no PEM CERTIFICATE blocks in it", path.display()));
    }
    Ok(certs)
}

/// webpki roots plus the certificates in `ca_file`, if any.
pub fn build(ca_file: Option<&Path>) -> Result<Arc<rustls::ClientConfig>, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = ca_file {
        for cert in load_certs(path)? {
            roots
                .add(cert)
                .map_err(|e| format!("CA file {}: certificate refused: {e}", path.display()))?;
        }
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// `ca_file` from the `runner.toml` at `config_path`. Read on its own (not
/// through `RunnerConfig`), so commands that run before enrolment, or with a
/// config that does not parse, still see it.
pub fn ca_file_in_config(config_path: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(config_path).ok()?;
    let table: toml::Table = toml::from_str(&text).ok()?;
    table
        .get("ca_file")?
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
}

/// The extra CA file this process trusts: `TMUXEDO_CA_FILE`, else
/// `ca_file` in `runner.toml`.
pub fn ca_file() -> Option<PathBuf> {
    resolve(std::env::var_os(CA_ENV), &crate::paths::config_path())
}

fn resolve(env: Option<std::ffi::OsString>, config_path: &Path) -> Option<PathBuf> {
    match env {
        Some(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => ca_file_in_config(config_path),
    }
}

/// What enrolment writes as `ca_file`: `TMUXEDO_CA_FILE` (made absolute,
/// since the service runs from another directory), else the `ca_file` of the
/// config being replaced, so enrolling again keeps it.
pub fn ca_file_for_enrol(config_path: &Path) -> Option<String> {
    resolve(std::env::var_os(CA_ENV), config_path)
        .map(|p| std::path::absolute(&p).unwrap_or(p))
        .map(|p| p.to_string_lossy().into_owned())
}

static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();

fn shared() -> &'static Result<Arc<rustls::ClientConfig>, String> {
    CONFIG.get_or_init(|| build(ca_file().as_deref()))
}

/// Load the trust once and say whether it worked. Commands that talk to the
/// server call it first, so a bad `ca_file` stops them with its reason
/// instead of a later `UnknownIssuer`.
pub fn check() -> Result<(), String> {
    shared().as_ref().map(|_| ()).map_err(Clone::clone)
}

/// The shared client config. If the extra CA could not be loaded this says
/// why on stderr (once) and trusts the public roots only, so the connection
/// then fails with `UnknownIssuer` rather than the process panicking.
pub fn client_config() -> Arc<rustls::ClientConfig> {
    match shared() {
        Ok(c) => c.clone(),
        Err(e) => {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| eprintln!("tmuxedo: {e}; trusting the public roots only"));
            build(None).expect("the public roots alone always build")
        }
    }
}

/// A ureq agent builder that uses the shared trust.
pub fn agent_builder() -> ureq::AgentBuilder {
    ureq::AgentBuilder::new().tls_config(client_config())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_wins_then_config_then_nothing() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("runner.toml");
        assert_eq!(resolve(None, &cfg), None);
        std::fs::write(&cfg, "server='s'\ntoken='t'\nca_file='/etc/ca.pem'\n").unwrap();
        assert_eq!(resolve(None, &cfg), Some(PathBuf::from("/etc/ca.pem")));
        assert_eq!(resolve(Some("".into()), &cfg), Some(PathBuf::from("/etc/ca.pem")));
        assert_eq!(resolve(Some("/x.pem".into()), &cfg), Some(PathBuf::from("/x.pem")));
        std::fs::write(&cfg, "ca_file=''\n").unwrap();
        assert_eq!(resolve(None, &cfg), None);
    }

    #[test]
    fn bad_ca_files_are_errors() {
        let d = tempfile::tempdir().unwrap();
        let missing = d.path().join("nope.pem");
        assert!(build(Some(&missing)).unwrap_err().contains("nope.pem"));
        let empty = d.path().join("empty.pem");
        std::fs::write(&empty, "not a certificate\n").unwrap();
        assert!(build(Some(&empty)).unwrap_err().contains("no PEM CERTIFICATE"));
        assert!(build(None).is_ok());
    }
}
