//! Allow asks Windows Hello first (windows.md §8.3, §20.4): before the app
//! answers Allow to "Allow remote control?", the person proves they are at
//! this PC with Windows Hello (`UserConsentVerifier`: face, fingerprint or the
//! PIN). Deny never asks. On the Mac, Allow needs the Mac unlocked; here the
//! question is in a window anyone at an unlocked desk could click, so the
//! proof is asked for each Allow.
//!
//! Without Windows Hello (not set up, no device, turned off by policy) Allow
//! is refused with what to do; the question stays open, so Deny and the
//! timeout still work. The verifier's numbers (`UserConsentVerifierAvailability`,
//! `UserConsentVerificationResult`) are mapped here and tested on any OS; the
//! call is `win::hello`.

/// `UserConsentVerifierAvailability`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Available,
    DeviceNotPresent,
    NotConfiguredForUser,
    DisabledByPolicy,
    DeviceBusy,
    Other(i32),
}

impl Availability {
    pub fn from_raw(v: i32) -> Self {
        match v {
            0 => Self::Available,
            1 => Self::DeviceNotPresent,
            2 => Self::NotConfiguredForUser,
            3 => Self::DisabledByPolicy,
            4 => Self::DeviceBusy,
            n => Self::Other(n),
        }
    }
}

/// `UserConsentVerificationResult`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verification {
    Verified,
    DeviceNotPresent,
    NotConfiguredForUser,
    DisabledByPolicy,
    DeviceBusy,
    RetriesExhausted,
    Canceled,
    Other(i32),
}

impl Verification {
    pub fn from_raw(v: i32) -> Self {
        match v {
            0 => Self::Verified,
            1 => Self::DeviceNotPresent,
            2 => Self::NotConfiguredForUser,
            3 => Self::DisabledByPolicy,
            4 => Self::DeviceBusy,
            5 => Self::RetriesExhausted,
            6 => Self::Canceled,
            n => Self::Other(n),
        }
    }
}

/// The message Windows Hello shows.
pub fn prompt(pc: &str) -> String {
    let pc: String = pc.chars().filter(|c| !c.is_control()).take(60).collect();
    if pc.is_empty() {
        "Allow remote control of a terminal on this PC".into()
    } else {
        format!("Allow remote control of a terminal on {pc}")
    }
}

const SET_UP: &str =
    "Allowing needs Windows Hello on this PC (a PIN is enough): set it up in Settings → Accounts → Sign-in options. Until then you can only Deny.";

/// Whether Allow goes through. `verify` runs only when Windows Hello is there.
pub fn decide(
    available: Result<Availability, String>,
    verify: impl FnOnce() -> Result<Verification, String>,
) -> Result<(), String> {
    match available.map_err(|e| format!("Windows Hello could not be asked ({e}). Not allowed."))? {
        Availability::Available => {}
        Availability::DeviceBusy => return Err("Windows Hello is busy. Try Allow again.".into()),
        Availability::DisabledByPolicy => {
            return Err("Windows Hello is turned off on this PC by its administrator, so remote control cannot be allowed here. Turn off \"Ask on this PC\" in Guardrails to stop being asked.".into())
        }
        _ => return Err(SET_UP.into()),
    }
    match verify().map_err(|e| format!("Windows Hello could not be asked ({e}). Not allowed."))? {
        Verification::Verified => Ok(()),
        Verification::Canceled => Err("Not allowed: Windows Hello was cancelled.".into()),
        Verification::RetriesExhausted => Err("Not allowed: too many tries.".into()),
        Verification::DeviceBusy => Err("Windows Hello is busy. Try Allow again.".into()),
        Verification::NotConfiguredForUser | Verification::DeviceNotPresent => Err(SET_UP.into()),
        Verification::DisabledByPolicy => Err("Windows Hello is turned off on this PC by its administrator.".into()),
        Verification::Other(n) => Err(format!("Not allowed: Windows Hello answered {n}.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_verified_hello_allows() {
        let ok = |v| decide(Ok(Availability::Available), || Ok(Verification::from_raw(v)));
        assert_eq!(ok(0), Ok(()));
        for v in 1..=7 {
            assert!(ok(v).is_err(), "{v}");
        }
        assert!(ok(6).unwrap_err().contains("cancelled"));
        assert!(decide(Ok(Availability::Available), || Err("RPC".into())).is_err());
    }

    #[test]
    fn without_hello_nothing_is_asked_and_allow_is_refused() {
        for a in [0, 1, 2, 3, 4, 9].map(Availability::from_raw).into_iter().skip(1) {
            let mut asked = false;
            let r = decide(Ok(a), || {
                asked = true;
                Ok(Verification::Verified)
            });
            assert!(r.is_err() && !asked, "{a:?}");
        }
        assert!(decide(Ok(Availability::NotConfiguredForUser), || unreachable!())
            .unwrap_err()
            .contains("a PIN is enough"));
        assert!(decide(Err("no WinRT".into()), || unreachable!()).is_err());
    }

    #[test]
    fn prompts() {
        assert_eq!(prompt("DESKTOP-1"), "Allow remote control of a terminal on DESKTOP-1");
        assert_eq!(prompt("\u{7}"), "Allow remote control of a terminal on this PC");
        assert!(prompt(&"x".repeat(200)).len() < 100);
    }
}
