//! The pairing QR code as an SVG (the universal link; mac-pairing.md §2).

use qrcode::render::svg;
use qrcode::{EcLevel, QrCode};

/// An SVG drawing of `payload`, dark on light, with a quiet zone.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn svg(payload: &str) -> Result<String, String> {
    let code = QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::M).map_err(|e| e.to_string())?;
    Ok(code
        .render::<svg::Color<'_>>()
        .min_dimensions(220, 220)
        .dark_color(svg::Color("#111111"))
        .light_color(svg::Color("#ffffff"))
        .quiet_zone(true)
        .build())
}

#[cfg(test)]
mod tests {
    #[test]
    fn draws_the_link() {
        let s = super::svg("https://tmuxedo.dev/m/pair?code=abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG").unwrap();
        assert!(s.starts_with("<?xml") || s.starts_with("<svg"));
        assert!(s.contains("#111111"));
    }
}
