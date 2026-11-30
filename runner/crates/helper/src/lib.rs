//! `tmuxedo-helper`: separate-user isolation on Windows
//! (docs/design/windows.md §8.1).
//!
//! A Windows service running as LocalSystem, started on demand. It serves
//! one pipe, `\\.\pipe\tmuxedo-helper`, whose DACL admits only the owner
//! recorded at install, and does a fixed list of operations, one at a time,
//! never impersonating ([`proto::Request`]): `setup` (the hidden standard
//! account `tmuxedo`, its random password kept as an LSA secret and never
//! shown), `startRunner` / `stopRunner` / `runnerState` (the holder and the
//! runner as that account, each in a job object), `stopAll` (the kill
//! switch: every process of that account ends) and `uninstall`.
//!
//! Grants are not the helper's: the owner writes them on folders they own,
//! as themselves ([`grant`]; `tmuxedo-helper grant <folder>`).
//!
//! The decisions (requests, passwords, which folders may be granted, who a
//! folder's DACL lets in) are pure and tested on every OS; `win` holds the
//! Windows calls.

pub mod account;
pub mod acl;
pub mod grant;
pub mod proto;

#[cfg(windows)]
pub mod win;
