//! The two base64 forms on the wire: standard (the signer's `input`) and
//! base64url without padding (signatures, JWK coordinates, fingerprints).

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;

pub fn url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn std(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub fn from_std(s: &str) -> Option<Vec<u8>> {
    STANDARD.decode(s).ok()
}

pub fn from_url(s: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).ok()
}
