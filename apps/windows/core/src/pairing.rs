//! "Pair this PC" (docs/design/mac-pairing.md §2, windows.md §11.2).
//!
//! One attempt, approved from the phone (QR code: the universal link) or a
//! browser (the same page); the PC then collects its key-bound token by
//! polling, whatever approved it. The passkey path (Windows Hello's WebAuthn)
//! is a later slice.
//!
//! [`PairingApi`] is the HTTP calls over [`Http`]; [`PairingFlow`] is the
//! pairing screen's state machine, driven by [`PairingFlow::run`] with an
//! injected clock and sleep so tests walk every edge.

use crate::key::{fingerprint, public_jwk, sign_b64url, KeyStorage, MachineKey};
use crate::signing;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// HTTP to the configured server: `(status, JSON body)`; `Err` = not reached.
pub trait Http: Send + Sync {
    fn post(&self, path: &str, body: &Value, bearer: Option<&str>) -> Result<(u16, Value), String>;
    fn delete(&self, path: &str, body: &Value, bearer: Option<&str>) -> Result<(u16, Value), String>;
}

/// An error answer: `{error: {code, message}}` (web's ApiError) or `{error: "code"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub(crate) fn api_error(status: u16, json: &Value) -> ApiError {
    let e = &json["error"];
    let code = e["code"].as_str().or(e.as_str()).unwrap_or("error").to_string();
    let message = e["message"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("tmuxedo refused the request ({status} {code})."));
    ApiError { status, code, message }
}

/// What this PC says about itself when it asks to be paired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineFacts {
    pub device_name: String,
    pub model: Option<String>,
    /// `x86_64` or `aarch64`.
    pub arch: String,
    pub os_version: Option<String>,
    pub app_version: Option<String>,
}

impl MachineFacts {
    /// The architecture the app was built for, in the server's words.
    pub fn build_arch() -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "aarch64"
        } else {
            "x86_64"
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Started {
    pub pairing_id: String,
    pub poll_token: String,
    pub url: String,
    pub app_url: String,
    pub match_code: String,
    pub interval: u64,
    pub expires_in: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollResult {
    Pending {
        opened: bool,
    },
    SlowDown,
    Denied,
    Expired,
    ProofRefused,
    Delivered {
        runner_token: String,
        machine_id: String,
        server: String,
        method: String,
    },
}

/// The device-flow answers of `POST /api/pair/poll`, as the Mac's `pollResult`.
pub fn poll_result(status: u16, json: &Value) -> PollResult {
    if status == 200 {
        if let (Some(t), Some(m), Some(s)) = (
            json["runnerToken"].as_str(),
            json["machineId"].as_str(),
            json["server"].as_str(),
        ) {
            if signing::token_lookup(t).is_some() {
                return PollResult::Delivered {
                    runner_token: t.into(),
                    machine_id: m.into(),
                    server: s.into(),
                    method: json["method"].as_str().unwrap_or("approved").into(),
                };
            }
        }
    }
    match (status, json["error"].as_str()) {
        (428, _) | (_, Some("authorization_pending")) => PollResult::Pending {
            opened: json["opened"].as_bool().unwrap_or(false),
        },
        (429, _) | (_, Some("slow_down")) => PollResult::SlowDown,
        (403, _) | (_, Some("access_denied")) => PollResult::Denied,
        (401, _) | (_, Some("proof_invalid")) => PollResult::ProofRefused,
        _ => PollResult::Expired,
    }
}

pub struct PairingApi<H: Http> {
    pub http: H,
}

impl<H: Http> PairingApi<H> {
    pub fn new(http: H) -> Self {
        Self { http }
    }

    /// The body of `POST /api/pair/start` (the Windows app's shape).
    pub fn start_body(key: &dyn MachineKey, facts: &MachineFacts) -> Result<Value, ApiError> {
        let proof = sign_b64url(key, &signing::start(&fingerprint(key), &facts.device_name)).map_err(key_err)?;
        let mut body = json!({
            "client": "windows",
            "os": "windows",
            "arch": facts.arch,
            "publicKey": public_jwk(key),
            "proof": proof,
            "keyStorage": key.storage().as_str(),
            "deviceName": facts.device_name,
        });
        for (k, v) in [
            ("model", &facts.model),
            ("osVersion", &facts.os_version),
            ("appVersion", &facts.app_version),
        ] {
            if let Some(v) = v {
                body[k] = json!(v);
            }
        }
        Ok(body)
    }

    pub fn start(&self, key: &dyn MachineKey, facts: &MachineFacts) -> Result<Started, ApiError> {
        let (status, json) = self
            .http
            .post("api/pair/start", &Self::start_body(key, facts)?, None)
            .map_err(net_err)?;
        if status != 200 {
            return Err(api_error(status, &json));
        }
        serde_json::from_value(json).map_err(|_| ApiError {
            status,
            code: "bad_answer".into(),
            message: "tmuxedo answered something this app does not understand.".into(),
        })
    }

    pub fn poll(&self, s: &Started, key: &dyn MachineKey, now_ms: i64) -> Result<PollResult, ApiError> {
        let sig = sign_b64url(key, &signing::poll(&s.pairing_id, now_ms)).map_err(key_err)?;
        let body = json!({ "pairingId": s.pairing_id, "pollToken": s.poll_token, "ts": now_ms, "signature": sig });
        let (status, json) = self.http.post("api/pair/poll", &body, None).map_err(net_err)?;
        Ok(poll_result(status, &json))
    }

    /// Unpair from this PC: the server revokes the machine and its token at
    /// once (`DELETE /api/pair/machine`, signed with the key), before the app
    /// deletes the key and the token.
    pub fn unpair(&self, runner_token: &str, key: &dyn MachineKey, now_ms: i64) -> Result<(), ApiError> {
        let lookup = signing::token_lookup(runner_token).ok_or_else(|| ApiError {
            status: 0,
            code: "no_token".into(),
            message: "This PC is not paired.".into(),
        })?;
        let sig = sign_b64url(key, &signing::unpair(lookup, now_ms)).map_err(key_err)?;
        let (status, json) = self
            .http
            .delete(
                "api/pair/machine",
                &json!({ "ts": now_ms, "signature": sig }),
                Some(runner_token),
            )
            .map_err(net_err)?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(api_error(status, &json))
        }
    }
}

pub(crate) fn net_err(e: String) -> ApiError {
    ApiError {
        status: 0,
        code: "network".into(),
        message: e,
    }
}

fn key_err(e: crate::key::KeyError) -> ApiError {
    ApiError {
        status: 0,
        code: "key".into(),
        message: e.to_string(),
    }
}

/// What a finished pairing leaves on this PC (besides the key and the token).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedMachine {
    pub machine_id: String,
    pub name: String,
    pub server: String,
    pub method: String,
    pub paired_at_ms: i64,
    pub key_storage: String,
    pub key_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "phase", rename_all = "camelCase")]
pub enum Phase {
    Idle,
    Starting,
    /// Waiting for an approval; `opened`: someone has the approve screen open
    /// ("Confirm on your phone…").
    Waiting {
        opened: bool,
    },
    Paired {
        machine: PairedMachine,
    },
    Failed {
        message: String,
    },
}

/// What the pairing screen shows while waiting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Screen {
    /// What the QR code carries: the universal link (the phone app, or the browser without it).
    pub qr_payload: String,
    /// "Open in my browser".
    pub browser_url: String,
    /// "123 456".
    pub match_code: String,
    pub expires_at_ms: i64,
    /// "This PC's key is not hardware-bound" when there is no TPM.
    pub key_storage: String,
}

/// The longest the poll interval grows to after `slow_down`.
pub const MAX_INTERVAL: Duration = Duration::from_secs(30);

/// Called with each new phase (and the screen while waiting).
pub type PhaseFn<'a> = Box<dyn FnMut(&Phase, Option<&Screen>) + 'a>;
/// Told the started attempt.
pub type StartedFn<'a> = Box<dyn FnMut(&Started) + 'a>;

pub struct PairingFlow<'a, H: Http> {
    api: &'a PairingApi<H>,
    facts: MachineFacts,
    now_ms: Box<dyn Fn() -> i64 + 'a>,
    sleep: Box<dyn Fn(Duration) + 'a>,
    on_phase: PhaseFn<'a>,
    on_started: Option<StartedFn<'a>>,
}

impl<'a, H: Http> PairingFlow<'a, H> {
    pub fn new(
        api: &'a PairingApi<H>,
        facts: MachineFacts,
        now_ms: impl Fn() -> i64 + 'a,
        sleep: impl Fn(Duration) + 'a,
        on_phase: impl FnMut(&Phase, Option<&Screen>) + 'a,
    ) -> Self {
        Self {
            api,
            facts,
            now_ms: Box::new(now_ms),
            sleep: Box::new(sleep),
            on_phase: Box::new(on_phase),
            on_started: None,
        }
    }

    /// Told the started attempt (its id and poll token), for the passkey
    /// path's `/api/pair/self`; the poll token never reaches the window.
    pub fn on_started(mut self, f: impl FnMut(&Started) + 'a) -> Self {
        self.on_started = Some(Box::new(f));
        self
    }

    fn set(&mut self, p: Phase, screen: Option<&Screen>) -> Phase {
        (self.on_phase)(&p, screen);
        p
    }

    /// One attempt with `key` (the caller makes a NEW key for each pairing):
    /// start, then poll until delivered, denied, expired or `cancel`. Returns
    /// the final phase and, when paired, the runner token (which the caller
    /// stores at once and never shows).
    pub fn run(&mut self, key: &dyn MachineKey, cancel: &AtomicBool) -> (Phase, Option<String>) {
        self.set(Phase::Starting, None);
        let s = match self.api.start(key, &self.facts) {
            Ok(s) => s,
            Err(e) => return (self.set(Phase::Failed { message: e.message }, None), None),
        };
        if let Some(f) = self.on_started.as_mut() {
            f(&s);
        }
        let screen = Screen {
            qr_payload: s.app_url.clone(),
            browser_url: s.url.clone(),
            match_code: spaced(&s.match_code),
            expires_at_ms: (self.now_ms)() + (s.expires_in as i64) * 1000,
            key_storage: key.storage().as_str().into(),
        };
        let mut last = self.set(Phase::Waiting { opened: false }, Some(&screen));
        let mut interval = Duration::from_secs(s.interval.max(1));
        loop {
            (self.sleep)(interval);
            if cancel.load(Ordering::SeqCst) {
                return (self.set(Phase::Idle, None), None);
            }
            if (self.now_ms)() > screen.expires_at_ms + 10_000 {
                return (self.set(failed("The pairing expired. Start again."), None), None);
            }
            // A network blip is not the end: try again at the next tick.
            let Ok(r) = self.api.poll(&s, key, (self.now_ms)()) else {
                continue;
            };
            match r {
                PollResult::Pending { opened } => {
                    let p = Phase::Waiting { opened };
                    if p != last {
                        last = self.set(p, Some(&screen));
                    }
                }
                PollResult::SlowDown => interval = (interval + Duration::from_secs(2)).min(MAX_INTERVAL),
                PollResult::Denied => {
                    let m = "The pairing was denied, or the code did not match three times. Start again.";
                    return (self.set(failed(m), None), None);
                }
                PollResult::Expired => return (self.set(failed("The pairing expired. Start again."), None), None),
                PollResult::ProofRefused => {
                    return (
                        self.set(failed("tmuxedo did not accept this PC's key. Start again."), None),
                        None,
                    )
                }
                PollResult::Delivered {
                    runner_token,
                    machine_id,
                    server,
                    method,
                } => {
                    let machine = PairedMachine {
                        machine_id,
                        name: self.facts.device_name.clone(),
                        server,
                        method,
                        paired_at_ms: (self.now_ms)(),
                        key_storage: key.storage().as_str().into(),
                        key_fingerprint: fingerprint(key),
                    };
                    return (self.set(Phase::Paired { machine }, None), Some(runner_token));
                }
            }
        }
    }
}

fn failed(m: &str) -> Phase {
    Phase::Failed { message: m.into() }
}

/// "123456" → "123 456".
pub fn spaced(code: &str) -> String {
    if code.len() == 6 && code.is_ascii() {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_string()
    }
}

/// What the app says about a stored key (`keyStorage`), for the dashboard.
pub fn key_storage_label(s: KeyStorage) -> &'static str {
    match s {
        KeyStorage::Hardware => "Key in this PC's TPM",
        KeyStorage::Software => "Key not hardware-bound (this PC has no TPM)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::b64;
    use crate::key::test_key::{verify_der, TestKey};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// One request as the fake saw it: method, path, body, bearer.
    type Seen = (String, String, Value, Option<String>);

    /// Scripted answers, and every request kept for inspection.
    #[derive(Default)]
    struct Fake {
        answers: Mutex<VecDeque<Result<(u16, Value), String>>>,
        seen: Mutex<Vec<Seen>>,
    }

    impl Fake {
        fn with(answers: Vec<Result<(u16, Value), String>>) -> Self {
            Self {
                answers: Mutex::new(answers.into()),
                ..Default::default()
            }
        }
        fn next(&self, m: &str, path: &str, body: &Value, bearer: Option<&str>) -> Result<(u16, Value), String> {
            self.seen
                .lock()
                .unwrap()
                .push((m.into(), path.into(), body.clone(), bearer.map(str::to_string)));
            self.answers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err("no more answers".into()))
        }
    }

    impl Http for Fake {
        fn post(&self, path: &str, body: &Value, bearer: Option<&str>) -> Result<(u16, Value), String> {
            self.next("POST", path, body, bearer)
        }
        fn delete(&self, path: &str, body: &Value, bearer: Option<&str>) -> Result<(u16, Value), String> {
            self.next("DELETE", path, body, bearer)
        }
    }

    fn facts() -> MachineFacts {
        MachineFacts {
            device_name: "DESK-PC".into(),
            model: Some("Surface Laptop".into()),
            arch: "x86_64".into(),
            os_version: Some("10.0.26100".into()),
            app_version: Some("0.1.0".into()),
        }
    }

    fn started() -> Value {
        json!({
            "pairingId": "pair1", "pollToken": "poll-token", "url": "https://tmuxedo.dev/pair?code=L",
            "appUrl": "https://tmuxedo.dev/m/pair?code=L", "matchCode": "123456", "interval": 2, "expiresIn": 300,
        })
    }

    fn delivered() -> Value {
        json!({ "kind": "runner", "runnerToken": "tmr.LkUp.secret", "machineId": "m1", "server": "https://tmuxedo.dev", "method": "phone" })
    }

    fn verify_text(k: &TestKey, text: &str, sig: &Value) -> bool {
        verify_der(
            &k.verifying(),
            text.as_bytes(),
            &b64::from_url(sig.as_str().unwrap()).unwrap(),
        )
    }

    #[test]
    fn start_body_is_the_windows_shape_and_the_proof_verifies() {
        for storage in [KeyStorage::Hardware, KeyStorage::Software] {
            let k = TestKey::new(storage);
            let b = PairingApi::<Fake>::start_body(&k, &facts()).unwrap();
            assert_eq!(b["client"], "windows");
            assert_eq!(b["os"], "windows");
            assert_eq!(b["arch"], "x86_64");
            assert_eq!(b["keyStorage"], storage.as_str());
            assert_eq!(b["deviceName"], "DESK-PC");
            assert_eq!(b["model"], "Surface Laptop");
            assert_eq!(b["publicKey"], public_jwk(&k));
            assert!(verify_text(
                &k,
                &signing::start(&fingerprint(&k), "DESK-PC"),
                &b["proof"]
            ));
        }
        let mut bare = facts();
        bare.model = None;
        bare.os_version = None;
        let b = PairingApi::<Fake>::start_body(&TestKey::new(KeyStorage::Hardware), &bare).unwrap();
        assert!(b.get("model").is_none() && b.get("osVersion").is_none());
    }

    #[test]
    fn poll_answers() {
        assert_eq!(
            poll_result(428, &json!({"error":"authorization_pending","opened":true})),
            PollResult::Pending { opened: true }
        );
        assert_eq!(poll_result(428, &json!({})), PollResult::Pending { opened: false });
        assert_eq!(poll_result(429, &json!({"error":"slow_down"})), PollResult::SlowDown);
        assert_eq!(poll_result(403, &json!({"error":"access_denied"})), PollResult::Denied);
        assert_eq!(
            poll_result(401, &json!({"error":"proof_invalid"})),
            PollResult::ProofRefused
        );
        assert_eq!(poll_result(410, &json!({"error":"expired_token"})), PollResult::Expired);
        assert_eq!(poll_result(500, &Value::Null), PollResult::Expired);
        assert!(matches!(poll_result(200, &delivered()), PollResult::Delivered { .. }));
        // A 200 without a well-formed token is not a delivery.
        assert_eq!(
            poll_result(200, &json!({"runnerToken":"junk","machineId":"m","server":"s"})),
            PollResult::Expired
        );
    }

    type Ran = (Phase, Option<String>, Vec<Phase>, Fake, Vec<Duration>);

    fn run(fake: Fake, storage: KeyStorage, cancel_after: Option<usize>) -> Ran {
        let api = PairingApi::new(fake);
        let k = TestKey::new(storage);
        let clock = Cell::new(1_000_000i64);
        let sleeps = RefCell::new(Vec::new());
        let phases = RefCell::new(Vec::new());
        let cancel = AtomicBool::new(false);
        let told = RefCell::new(None);
        let (end, token) = {
            let mut flow = PairingFlow::new(
                &api,
                facts(),
                || clock.get(),
                |d| {
                    sleeps.borrow_mut().push(d);
                    clock.set(clock.get() + d.as_millis() as i64);
                    if cancel_after == Some(sleeps.borrow().len()) {
                        cancel.store(true, Ordering::SeqCst);
                    }
                },
                |p, _| phases.borrow_mut().push(p.clone()),
            )
            .on_started(|s| *told.borrow_mut() = Some(s.pairing_id.clone()));
            flow.run(&k, &cancel)
        };
        if !matches!(phases.borrow().get(1), None | Some(Phase::Failed { .. })) {
            assert_eq!(told.borrow().as_deref(), Some("pair1"), "the started attempt is told");
        }
        // Every poll is signed by the key over its own timestamp.
        for (_, path, body, _) in api.http.seen.lock().unwrap().iter() {
            if path == "api/pair/poll" {
                let text = signing::poll("pair1", body["ts"].as_i64().unwrap());
                assert!(verify_text(&k, &text, &body["signature"]));
                assert_eq!(body["pollToken"], "poll-token");
            }
        }
        (end, token, phases.into_inner(), api.http, sleeps.into_inner())
    }

    #[test]
    fn happy_path_waits_shows_opened_then_pairs() {
        let fake = Fake::with(vec![
            Ok((200, started())),
            Ok((428, json!({"error":"authorization_pending","opened":false}))),
            Err("offline for a moment".into()),
            Ok((428, json!({"error":"authorization_pending","opened":true}))),
            Ok((428, json!({"error":"authorization_pending","opened":true}))),
            Ok((200, delivered())),
        ]);
        let (end, token, phases, _, sleeps) = run(fake, KeyStorage::Software, None);
        assert_eq!(token.as_deref(), Some("tmr.LkUp.secret"));
        let Phase::Paired { machine } = &end else {
            panic!("{end:?}")
        };
        assert_eq!(machine.machine_id, "m1");
        assert_eq!(machine.method, "phone");
        assert_eq!(machine.key_storage, "software");
        assert_eq!(
            phases[..3],
            [
                Phase::Starting,
                Phase::Waiting { opened: false },
                Phase::Waiting { opened: true }
            ]
        );
        assert_eq!(phases.len(), 4, "an unchanged pending is not a new phase: {phases:?}");
        assert!(sleeps.iter().all(|d| *d == Duration::from_secs(2)));
    }

    #[test]
    fn slow_down_backs_off() {
        let fake = Fake::with(vec![
            Ok((200, started())),
            Ok((429, json!({"error":"slow_down"}))),
            Ok((429, json!({"error":"slow_down"}))),
            Ok((200, delivered())),
        ]);
        let (_, token, _, _, sleeps) = run(fake, KeyStorage::Hardware, None);
        assert!(token.is_some());
        assert_eq!(
            sleeps,
            vec![Duration::from_secs(2), Duration::from_secs(4), Duration::from_secs(6)]
        );
    }

    #[test]
    fn denied_expired_refused_and_start_errors_end_it() {
        for (answer, words) in [
            ((403, json!({"error":"access_denied"})), "denied"),
            ((410, json!({"error":"expired_token"})), "expired"),
            ((401, json!({"error":"proof_invalid"})), "did not accept"),
        ] {
            let (end, token, ..) = run(
                Fake::with(vec![Ok((200, started())), Ok(answer)]),
                KeyStorage::Hardware,
                None,
            );
            assert!(token.is_none());
            let Phase::Failed { message } = end else { panic!() };
            assert!(message.contains(words), "{message}");
        }
        let refused = (
            400,
            json!({"error":{"code":"invalid_key_storage","message":"keyStorage must be \"hardware\" or \"software\"."}}),
        );
        let (end, ..) = run(Fake::with(vec![Ok(refused)]), KeyStorage::Hardware, None);
        assert_eq!(
            end,
            Phase::Failed {
                message: "keyStorage must be \"hardware\" or \"software\".".into()
            }
        );
        let (end, ..) = run(
            Fake::with(vec![Err("tmuxedo could not be reached.".into())]),
            KeyStorage::Hardware,
            None,
        );
        assert_eq!(
            end,
            Phase::Failed {
                message: "tmuxedo could not be reached.".into()
            }
        );
    }

    #[test]
    fn the_clock_ends_an_attempt_nobody_answers() {
        let mut answers = vec![Ok((200, started()))];
        answers.extend((0..200).map(|_| Err::<(u16, Value), String>("offline".into())));
        let (end, token, _, _, sleeps) = run(Fake::with(answers), KeyStorage::Hardware, None);
        assert!(token.is_none());
        assert_eq!(end, failed("The pairing expired. Start again."));
        // 300 s plus the 10 s grace, at 2 s a tick.
        assert_eq!(sleeps.len(), 156);
    }

    #[test]
    fn cancel_goes_back_to_idle() {
        let mut answers = vec![Ok((200, started()))];
        answers.extend((0..10).map(|_| Ok((428, json!({"error":"authorization_pending"})))));
        let (end, token, _, fake, _) = run(Fake::with(answers), KeyStorage::Hardware, Some(3));
        assert_eq!(end, Phase::Idle);
        assert!(token.is_none());
        assert_eq!(
            fake.seen.lock().unwrap().len(),
            3,
            "start + two polls, none after the cancel"
        );
    }

    #[test]
    fn unpair_is_signed_and_carries_the_token() {
        let k = TestKey::new(KeyStorage::Hardware);
        let api = PairingApi::new(Fake::with(vec![
            Ok((200, json!({"ok":true}))),
            Ok((401, json!({"error":{"code":"unauthorized","message":"no"}}))),
        ]));
        api.unpair("tmr.LkUp.secret", &k, 42).unwrap();
        let seen = api.http.seen.lock().unwrap().clone();
        let (m, path, body, bearer) = &seen[0];
        assert_eq!(
            (m.as_str(), path.as_str(), bearer.as_deref()),
            ("DELETE", "api/pair/machine", Some("tmr.LkUp.secret"))
        );
        assert_eq!(body["ts"], 42);
        assert!(verify_text(&k, &signing::unpair("LkUp", 42), &body["signature"]));
        assert_eq!(api.unpair("tmr.LkUp.secret", &k, 43).unwrap_err().code, "unauthorized");
        assert_eq!(api.unpair("not-a-token", &k, 44).unwrap_err().code, "no_token");
    }

    #[test]
    fn small_words() {
        assert_eq!(spaced("123456"), "123 456");
        assert_eq!(spaced("12"), "12");
        assert!(key_storage_label(KeyStorage::Software).contains("not hardware-bound"));
    }
}
