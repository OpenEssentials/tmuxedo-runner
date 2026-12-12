//! A self-hosted server on a private CA: with its CA in `ca_file` the runner's
//! HTTPS (and, through the same config, its gateway WebSocket) connects;
//! without it the handshake fails `UnknownIssuer`, as before.

use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

struct PrivateCa {
    ca_pem: String,
    server_cert: CertificateDer<'static>,
    server_key: PrivateKeyDer<'static>,
}

fn private_ca() -> PrivateCa {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .signed_by(&key, &ca_cert, &ca_key)
        .unwrap();
    PrivateCa {
        ca_pem: ca_cert.pem(),
        server_cert: leaf.der().clone(),
        server_key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
    }
}

/// An HTTPS server on 127.0.0.1 that answers `ok` to `conns` connections.
fn serve(ca: &PrivateCa, conns: usize) -> u16 {
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![ca.server_cert.clone()], ca.server_key.clone_key())
        .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for sock in listener.incoming().take(conns) {
            let Ok(sock) = sock else { continue };
            let conn = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, sock);
            let mut req = Vec::new();
            let mut buf = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match tls.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let _ = tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            let _ = tls.flush();
        }
    });
    port
}

#[test]
fn ca_file_trusts_a_private_ca_proof_runner_private_ca() {
    let ca = private_ca();
    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("ca.pem");
    std::fs::write(&ca_file, &ca.ca_pem).unwrap();
    let port = serve(&ca, 2);
    let url = format!("https://localhost:{port}/api/health");

    let trusting = ureq::AgentBuilder::new()
        .tls_config(tmuxedo_runner::tls::build(Some(&ca_file)).unwrap())
        .build();
    let r = trusting.get(&url).call().expect("trusts the private CA");
    assert_eq!(r.into_string().unwrap(), "ok");

    let public_only = ureq::AgentBuilder::new()
        .tls_config(tmuxedo_runner::tls::build(None).unwrap())
        .build();
    let err = public_only.get(&url).call().unwrap_err().to_string();
    assert!(err.contains("UnknownIssuer"), "{err}");
}

#[test]
fn runner_toml_carries_ca_file() {
    // `ca_file` in runner.toml is read both by the trust and by RunnerConfig.
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("runner.toml");
    std::fs::write(&cfg, "server='s'\ntoken='t'\nca_file='/etc/tmuxedo/ca.pem'\n").unwrap();
    assert_eq!(
        tmuxedo_runner::tls::ca_file_in_config(&cfg).as_deref(),
        Some(std::path::Path::new("/etc/tmuxedo/ca.pem"))
    );
    let loaded = tmuxedo_runner::config::RunnerConfig::load(&cfg).unwrap();
    assert_eq!(loaded.ca_file.as_deref(), Some("/etc/tmuxedo/ca.pem"));
}
