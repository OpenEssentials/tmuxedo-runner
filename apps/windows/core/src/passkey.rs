//! Pairing with a passkey (windows.md §11.2; mac-pairing.md §2.3 path 2),
//! through Windows Hello's WebAuthn (`webauthn.dll`, `win::webauthn`).
//!
//! The same server calls as the Mac, so **no server work**:
//!
//!   POST /api/mobile/v1/auth/passkey/options {}          → {nonce, options}
//!   Windows Hello: an assertion for RP `options.rpId`, user verification
//!     required; the app builds the client data with the server's origin
//!     (webauthn.dll takes the caller's client data as is)
//!   POST /api/mobile/v1/auth/passkey/verify {nonce, response, deviceName}
//!                                                          → a verified app grant
//!   POST /api/pair/self {pairingId, pollToken}  (bearer)  → approved
//!   POST /api/mobile/v1/auth/signout {refreshToken} (bearer): the PC keeps
//!     no user session, only its machine credential
//!
//! The pairing's poll then delivers the token as for the other paths.

use crate::b64;
use crate::pairing::{api_error, net_err, ApiError, Http, PairingApi, Started};
use serde_json::{json, Value};

/// What Windows Hello is asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssertRequest {
    pub rp_id: String,
    /// The client data JSON, byte for byte what is hashed and sent back.
    pub client_data_json: String,
    /// Credential ids the server allows (empty: any of this RP's passkeys).
    pub allow: Vec<Vec<u8>>,
    pub timeout_ms: u32,
}

/// What Windows Hello answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assertion {
    pub credential_id: Vec<u8>,
    pub authenticator_data: Vec<u8>,
    pub signature: Vec<u8>,
    pub user_handle: Option<Vec<u8>>,
}

pub trait Authenticator {
    /// `Err` with code `cancelled` when the person closed the Windows Hello sheet.
    fn assert(&self, req: &AssertRequest) -> Result<Assertion, ApiError>;
}

fn bad(code: &str, message: &str) -> ApiError {
    ApiError {
        status: 0,
        code: code.into(),
        message: message.into(),
    }
}

/// `https://host[:port]` of the server, as the browser would send it; only
/// https (or a loopback test server).
pub fn origin_of(server: &str) -> Option<String> {
    let (scheme, rest) = server.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    if host.is_empty() || host.contains('@') {
        return None;
    }
    let loopback = host
        .split(':')
        .next()
        .is_some_and(|h| h == "127.0.0.1" || h == "localhost");
    match scheme {
        "https" => Some(format!("https://{}", host.to_ascii_lowercase())),
        "http" if loopback => Some(format!("http://{host}")),
        _ => None,
    }
}

/// The client data JSON of a `webauthn.get` ceremony (WebAuthn §5.8.1). The
/// server parses it, so key order does not matter; the bytes sent back are
/// exactly the bytes Windows Hello hashed.
pub fn client_data_json(challenge_b64url: &str, origin: &str) -> String {
    json!({ "type": "webauthn.get", "challenge": challenge_b64url, "origin": origin, "crossOrigin": false }).to_string()
}

/// The server's request options → what Windows Hello is asked for. The RP id
/// must be the server's host or a parent domain of it (as a browser checks).
pub fn request_from_options(options: &Value, server: &str) -> Result<AssertRequest, ApiError> {
    let origin = origin_of(server).ok_or_else(|| bad("bad_server", "Passkeys need an https:// server."))?;
    let challenge = options["challenge"]
        .as_str()
        .filter(|c| b64::from_url(c).is_some_and(|b| b.len() >= 16))
        .ok_or_else(|| bad("bad_options", "tmuxedo sent passkey options without a challenge."))?;
    let host = origin
        .split_once("://")
        .map(|(_, h)| h.split(':').next().unwrap_or(h).to_string())
        .unwrap_or_default();
    let rp_id = options["rpId"].as_str().unwrap_or(&host).to_ascii_lowercase();
    if !(host == rp_id || host.ends_with(&format!(".{rp_id}"))) || rp_id.is_empty() {
        return Err(bad("bad_options", "tmuxedo asked for a passkey of another site."));
    }
    let allow = options["allowCredentials"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["id"].as_str().and_then(b64::from_url))
        .collect();
    let timeout_ms = options["timeout"].as_u64().unwrap_or(120_000).clamp(30_000, 300_000) as u32;
    Ok(AssertRequest {
        rp_id,
        client_data_json: client_data_json(challenge, &origin),
        allow,
        timeout_ms,
    })
}

/// The `AuthenticationResponseJSON` the server verifies (as the Mac sends it).
pub fn response_json(a: &Assertion, client_data_json: &str) -> Value {
    let mut response = json!({
        "clientDataJSON": b64::url(client_data_json.as_bytes()),
        "authenticatorData": b64::url(&a.authenticator_data),
        "signature": b64::url(&a.signature),
    });
    if let Some(u) = a.user_handle.as_ref().filter(|u| !u.is_empty()) {
        response["userHandle"] = json!(b64::url(u));
    }
    let id = b64::url(&a.credential_id);
    json!({
        "id": id, "rawId": id, "type": "public-key", "response": response,
        "clientExtensionResults": {},
    })
}

impl<H: Http> PairingApi<H> {
    fn post_ok(&self, path: &str, body: &Value, bearer: Option<&str>) -> Result<Value, ApiError> {
        let (status, json) = self.http.post(path, body, bearer).map_err(net_err)?;
        if (200..300).contains(&status) {
            Ok(json)
        } else {
            Err(api_error(status, &json))
        }
    }

    /// Approve this PC's own pairing attempt with a passkey; returns the
    /// method the server recorded. The app session is signed out whatever
    /// happens after it was created.
    pub fn approve_with_passkey(
        &self,
        started: &Started,
        server: &str,
        auth: &dyn Authenticator,
        device_name: &str,
    ) -> Result<String, ApiError> {
        let o = self.post_ok("api/mobile/v1/auth/passkey/options", &json!({}), None)?;
        let nonce = o["nonce"]
            .as_str()
            .ok_or_else(|| bad("bad_answer", "tmuxedo answered without passkey options."))?;
        let req = request_from_options(&o["options"], server)?;
        let a = auth.assert(&req)?;
        let body =
            json!({ "nonce": nonce, "response": response_json(&a, &req.client_data_json), "deviceName": device_name });
        let g = self.post_ok("api/mobile/v1/auth/passkey/verify", &body, None)?;
        let (Some(access), refresh) = (g["accessToken"].as_str(), g["refreshToken"].as_str()) else {
            return Err(bad("bad_answer", "tmuxedo answered the passkey without a session."));
        };
        let result = if g["mfa"]["verified"].as_bool() != Some(true) {
            Err(bad(
                "mfa_required",
                "This sign-in needs another step. Use your phone or the browser to approve this PC.",
            ))
        } else {
            self.post_ok(
                "api/pair/self",
                &json!({ "pairingId": started.pairing_id, "pollToken": started.poll_token }),
                Some(access),
            )
            .map(|v| v["machine"]["method"].as_str().unwrap_or("passkey").to_string())
        };
        let mut out = json!({});
        if let Some(r) = refresh {
            out["refreshToken"] = json!(r);
        }
        let _ = self.http.post("api/mobile/v1/auth/signout", &out, Some(access));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const CHALLENGE: &str = "AAECAwQFBgcICQoLDA0ODxAREhM";

    struct Script {
        answers: Mutex<Vec<(u16, Value)>>,
        seen: Mutex<Vec<(String, Value, Option<String>)>>,
    }
    impl Http for Script {
        fn post(&self, path: &str, body: &Value, bearer: Option<&str>) -> Result<(u16, Value), String> {
            self.seen
                .lock()
                .unwrap()
                .push((path.into(), body.clone(), bearer.map(Into::into)));
            let mut a = self.answers.lock().unwrap();
            if a.is_empty() {
                return Ok((200, json!({})));
            }
            Ok(a.remove(0))
        }
        fn delete(&self, _: &str, _: &Value, _: Option<&str>) -> Result<(u16, Value), String> {
            unreachable!()
        }
    }

    struct Hello(Result<Assertion, ApiError>, Mutex<Option<AssertRequest>>);
    impl Authenticator for Hello {
        fn assert(&self, req: &AssertRequest) -> Result<Assertion, ApiError> {
            *self.1.lock().unwrap() = Some(req.clone());
            self.0.clone()
        }
    }

    fn assertion() -> Assertion {
        Assertion {
            credential_id: vec![1, 2, 3],
            authenticator_data: vec![4],
            signature: vec![5],
            user_handle: Some(vec![6]),
        }
    }

    fn started() -> Started {
        Started {
            pairing_id: "pid".into(),
            poll_token: "ptok".into(),
            url: String::new(),
            app_url: String::new(),
            match_code: String::new(),
            interval: 2,
            expires_in: 300,
        }
    }

    fn options() -> (u16, Value) {
        (
            200,
            json!({ "nonce": "n1", "options": { "challenge": CHALLENGE, "rpId": "tmuxedo.dev", "allowCredentials": [{ "id": "AQID", "type": "public-key" }] } }),
        )
    }

    #[test]
    fn origins_and_rp_ids() {
        assert_eq!(
            origin_of("https://TMUXEDO.dev/").as_deref(),
            Some("https://tmuxedo.dev")
        );
        assert_eq!(
            origin_of("http://127.0.0.1:3000").as_deref(),
            Some("http://127.0.0.1:3000")
        );
        assert_eq!(origin_of("http://tmuxedo.dev"), None);
        assert_eq!(origin_of("https://a@b"), None);
        let o = json!({ "challenge": CHALLENGE, "rpId": "tmuxedo.dev" });
        assert!(request_from_options(&o, "https://app.tmuxedo.dev").is_ok());
        assert!(request_from_options(&o, "https://eviltmuxedo.dev").is_err());
        assert!(request_from_options(&json!({ "challenge": "AA" }), "https://tmuxedo.dev").is_err());
        let r = request_from_options(&json!({ "challenge": CHALLENGE }), "https://tmuxedo.dev").unwrap();
        assert_eq!(r.rp_id, "tmuxedo.dev");
        assert_eq!(
            r.client_data_json,
            format!(
                r#"{{"challenge":"{CHALLENGE}","crossOrigin":false,"origin":"https://tmuxedo.dev","type":"webauthn.get"}}"#
            )
        );
    }

    #[test]
    fn the_whole_path_and_the_session_is_signed_out() {
        let http = Script {
            answers: Mutex::new(vec![
                options(),
                (
                    200,
                    json!({ "accessToken": "acc", "refreshToken": "ref", "mfa": { "verified": true } }),
                ),
                (200, json!({ "ok": true, "machine": { "method": "passkey" } })),
            ]),
            seen: Mutex::new(vec![]),
        };
        let api = PairingApi::new(http);
        let hello = Hello(Ok(assertion()), Mutex::new(None));
        let m = api
            .approve_with_passkey(&started(), "https://tmuxedo.dev", &hello, "PC")
            .unwrap();
        assert_eq!(m, "passkey");
        assert_eq!(hello.1.lock().unwrap().as_ref().unwrap().allow, vec![vec![1u8, 2, 3]]);
        let seen = api.http.seen.lock().unwrap();
        let paths: Vec<_> = seen.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(
            paths,
            [
                "api/mobile/v1/auth/passkey/options",
                "api/mobile/v1/auth/passkey/verify",
                "api/pair/self",
                "api/mobile/v1/auth/signout"
            ]
        );
        assert_eq!(seen[1].1["nonce"], "n1");
        assert_eq!(seen[1].1["response"]["rawId"], "AQID");
        assert_eq!(seen[1].1["response"]["response"]["userHandle"], "Bg");
        assert_eq!(seen[2].1, json!({ "pairingId": "pid", "pollToken": "ptok" }));
        assert_eq!(seen[2].2.as_deref(), Some("acc"));
        assert_eq!(seen[3].1, json!({ "refreshToken": "ref" }));
    }

    #[test]
    fn a_refused_self_approval_still_signs_out() {
        let http = Script {
            answers: Mutex::new(vec![
                options(),
                (
                    200,
                    json!({ "accessToken": "acc", "refreshToken": "ref", "mfa": { "verified": true } }),
                ),
                (
                    403,
                    json!({ "error": { "code": "step_up_required", "message": "Confirm it's you." } }),
                ),
            ]),
            seen: Mutex::new(vec![]),
        };
        let api = PairingApi::new(http);
        let e = api
            .approve_with_passkey(
                &started(),
                "https://tmuxedo.dev",
                &Hello(Ok(assertion()), Mutex::new(None)),
                "PC",
            )
            .unwrap_err();
        assert_eq!(e.code, "step_up_required");
        assert_eq!(
            api.http.seen.lock().unwrap().last().unwrap().0,
            "api/mobile/v1/auth/signout"
        );
    }

    #[test]
    fn unverified_and_cancelled() {
        let http = Script {
            answers: Mutex::new(vec![
                options(),
                (200, json!({ "accessToken": "acc", "mfa": { "verified": false } })),
            ]),
            seen: Mutex::new(vec![]),
        };
        let api = PairingApi::new(http);
        let hello = Hello(Ok(assertion()), Mutex::new(None));
        let e = api
            .approve_with_passkey(&started(), "https://tmuxedo.dev", &hello, "PC")
            .unwrap_err();
        assert_eq!(e.code, "mfa_required");
        assert!(!api.http.seen.lock().unwrap().iter().any(|s| s.0 == "api/pair/self"));

        let http = Script {
            answers: Mutex::new(vec![options()]),
            seen: Mutex::new(vec![]),
        };
        let api = PairingApi::new(http);
        let hello = Hello(Err(bad("cancelled", "Cancelled.")), Mutex::new(None));
        let e = api
            .approve_with_passkey(&started(), "https://tmuxedo.dev", &hello, "PC")
            .unwrap_err();
        assert_eq!(e.code, "cancelled");
        assert_eq!(
            api.http.seen.lock().unwrap().len(),
            1,
            "no session was made, none to sign out"
        );
    }
}
