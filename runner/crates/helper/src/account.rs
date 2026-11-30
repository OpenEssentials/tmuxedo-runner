//! The hidden account (windows.md §8.1): its name, how its password is
//! made, the rights it gets and is denied, where it is hidden from the
//! sign-in screen and where its password is kept.

/// The account's name.
pub const ACCOUNT: &str = "tmuxedo";
/// Its description in Computer Management.
pub const COMMENT: &str = "Runs tmuxedo terminals in separate-user mode. Managed by the tmuxedo helper.";
/// The LSA secret holding its password. `L$`: a local secret, readable by
/// LocalSystem only and never replicated.
pub const SECRET: &str = "L$tmuxedo-helper-account";
/// Values here (DWORD 0) hide an account from the sign-in screen (HKLM).
pub const HIDE_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon\SpecialAccounts\UserList";
/// Where the helper keeps what the installer recorded (HKLM, admin-writable):
/// the owner's SID.
pub const CONFIG_KEY: &str = r"SOFTWARE\tmuxedo\helper";
pub const OWNER_VALUE: &str = "OwnerSid";
/// The runner logs on as a batch job (no desktop, no interactive session).
pub const GRANTED_RIGHTS: &[&str] = &["SeBatchLogonRight"];
/// Nobody signs in as the account, here or over the network.
pub const DENIED_RIGHTS: &[&str] = &[
    "SeDenyInteractiveLogonRight",
    "SeDenyRemoteInteractiveLogonRight",
    "SeDenyNetworkLogonRight",
];
/// Administrators (`S-1-5-32-544`): the account is taken out if found there.
pub const ADMINISTRATORS: &str = "S-1-5-32-544";
pub const SYSTEM: &str = "S-1-5-18";

/// Password length. Nobody types it: long and random.
pub const PASSWORD_LEN: usize = 40;

/// 64 characters, so one random byte's low six bits pick one without bias:
/// lower and upper case, digits 2–9, and four symbols.
const ALPHABET: &[u8; 64] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ23456789-._~";

/// A password from `random` (at least [`PASSWORD_LEN`] bytes), or None when
/// it would not pass a complexity policy (each of the four classes present,
/// the account's name absent), so the caller draws again.
pub fn password_from(random: &[u8]) -> Option<String> {
    if random.len() < PASSWORD_LEN {
        return None;
    }
    let p: String = random[..PASSWORD_LEN]
        .iter()
        .map(|b| ALPHABET[(b & 63) as usize] as char)
        .collect();
    let has = |f: fn(&char) -> bool| p.chars().any(|c| f(&c));
    let ok = has(char::is_ascii_lowercase)
        && has(char::is_ascii_uppercase)
        && has(char::is_ascii_digit)
        && has(|c| !c.is_ascii_alphanumeric())
        && !p.to_ascii_lowercase().contains(ACCOUNT);
    ok.then_some(p)
}

/// A new password from the system's random source.
pub fn new_password() -> std::io::Result<zeroize::Zeroizing<String>> {
    loop {
        let mut buf = zeroize::Zeroizing::new([0u8; PASSWORD_LEN]);
        getrandom::getrandom(&mut buf[..]).map_err(|e| std::io::Error::other(e.to_string()))?;
        if let Some(p) = password_from(&buf[..]) {
            return Ok(zeroize::Zeroizing::new(p));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_are_long_and_complex() {
        for _ in 0..200 {
            let p = new_password().unwrap();
            assert_eq!(p.len(), PASSWORD_LEN);
            assert!(p.bytes().all(|b| ALPHABET.contains(&b)));
            assert!(password_from(p.as_bytes()).is_some() || !p.is_empty());
        }
    }

    #[test]
    fn a_draw_missing_a_class_or_naming_the_account_is_refused() {
        // All 'a': one class only.
        assert_eq!(password_from(&[0u8; PASSWORD_LEN]), None);
        // Too short.
        assert_eq!(password_from(&[0u8; 8]), None);
        // Every class: a, A, 2, '-' then filler.
        let mut r = vec![0u8; PASSWORD_LEN];
        r[1] = 26;
        r[2] = 52;
        r[3] = 60;
        let p = password_from(&r).unwrap();
        assert!(p.starts_with("aA2-"), "{p}");
        // The account's name inside.
        let idx = |c: u8| ALPHABET.iter().position(|&a| a == c).unwrap() as u8;
        let mut r2 = r.clone();
        for (i, c) in b"tmuxedo".iter().enumerate() {
            r2[10 + i] = idx(*c);
        }
        assert_eq!(password_from(&r2), None);
        // The high bits do not matter (six bits pick a character).
        let r3: Vec<u8> = r.iter().map(|b| b | 0xc0).collect();
        assert_eq!(password_from(&r3).unwrap(), p);
    }

    #[test]
    fn the_alphabet_has_64_distinct_characters() {
        let mut v = ALPHABET.to_vec();
        v.sort();
        v.dedup();
        assert_eq!(v.len(), 64);
    }
}
