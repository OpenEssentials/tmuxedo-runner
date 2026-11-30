//! The tmuxedo Windows app's core (docs/design/windows.md §11, §20).
//!
//! The app follows the Mac app's behaviour (docs/design/mac-pairing.md), not
//! its code:
//!
//! - [`key`]: the machine key. A TPM key through the Microsoft Platform Crypto
//!   Provider (ECDSA P-256, non-exportable, no UI); without a TPM a
//!   non-exportable key in the Microsoft Software KSP, and pairing says
//!   `keyStorage: "software"`.
//! - [`store`]: the runner token, kept in Windows Credential Manager (local
//!   persistence, never roaming).
//! - [`wire`]: the signer the runner talks to over its inherited pipe
//!   (`TMUXEDO_SIGNER_HANDLE`): one JSON line each way, and it signs ONLY a
//!   `tmuxedo-runner-proof-v1` input naming this machine's own token.
//! - [`launch`]: what the runner is started with (arguments, environment,
//!   the command line and environment block `CreateProcessW` takes).
//! - [`supervisor`]: restart with backoff; exit 78 (4003 revoked or proof
//!   failed) is never retried.
//! - [`pairing`]: `POST /api/pair/start` and `/api/pair/poll`, and the state
//!   machine of the pairing screen (QR code and browser link).
//!
//! - [`localapi`] / [`dashboard`]: the runner's local API pipe and the
//!   dashboard's session cards (needs-you first), the tray's colour.
//! - [`shells`]: the "new session" sheet (PowerShell, cmd, Git Bash, WSL).
//! - [`notices`]: local toasts, never with terminal content.
//! - [`integrity`]: the Authenticode decision before each runner launch.
//! - [`settings`], [`confirm`]: the guardrails (observe-only, confirm on this
//!   PC, the pinned account) and the confirm broker behind the signer pipe.
//! - [`passkey`]: pairing with a passkey (Windows Hello's WebAuthn).
//! - [`facts`]: the model and Windows version the pairing reports.
//! - [`helper`]: separate-user isolation over the helper service (setup,
//!   grants, the account's runner and its signer pipe, `stopAll`).
//! - [`consent`]: Windows Hello before Allow on remote control.
//! - [`holdertask`]: the holder's logon task (full-access mode).
//! - [`sshkeys`]: the ssh-agent's keys, held by the TPM, over the signer.
//!
//! Every platform call sits behind a trait ([`key::KeyProvider`],
//! [`store::TokenStore`], [`pairing::Http`]), so the rules are unit-tested on
//! any OS; the Windows implementations are in `win` (compiled on Windows only).

pub mod b64;
pub mod confirm;
pub mod consent;
pub mod dashboard;
pub mod facts;
pub mod helper;
pub mod holdertask;
pub mod http;
pub mod integrity;
pub mod key;
pub mod launch;
pub mod localapi;
pub mod notices;
pub mod pairing;
pub mod passkey;
pub mod settings;
pub mod shells;
pub mod signing;
pub mod sshkeys;
pub mod store;
pub mod supervisor;
pub mod wire;

#[cfg(windows)]
pub mod win;

/// The app's version, sent as `appVersion` when pairing.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
