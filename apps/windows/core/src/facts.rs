//! What this PC says about itself when it pairs (the Mac sends model and OS
//! version too): read from the registry by the app, formatted here.

/// `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion`'s `ProductName`,
/// `DisplayVersion`, `CurrentBuildNumber`, `UBR` → "Windows 11 Pro 24H2
/// (26100.2314)". `ProductName` still says "Windows 10" on Windows 11; the
/// build number decides (22000 and later is 11).
pub fn os_version(
    product: Option<&str>,
    display: Option<&str>,
    build: Option<u32>,
    ubr: Option<u32>,
) -> Option<String> {
    let build = build?;
    let major = if build >= 22_000 { "Windows 11" } else { "Windows 10" };
    let edition = product
        .map(str::trim)
        .and_then(|p| p.strip_prefix("Windows 10").or_else(|| p.strip_prefix("Windows 11")))
        .map(str::trim)
        .filter(|e| !e.is_empty() && e.len() <= 40);
    let mut s = major.to_string();
    if let Some(e) = edition {
        s.push(' ');
        s.push_str(e);
    }
    if let Some(d) = display.map(str::trim).filter(|d| !d.is_empty() && d.len() <= 8) {
        s.push(' ');
        s.push_str(d);
    }
    s.push_str(&match ubr {
        Some(u) => format!(" ({build}.{u})"),
        None => format!(" ({build})"),
    });
    Some(s)
}

/// Firmware placeholders that are not a model.
const PLACEHOLDERS: &[&str] = &[
    "system product name",
    "system manufacturer",
    "to be filled by o.e.m.",
    "default string",
    "not applicable",
    "none",
    "",
];

/// `HKLM\HARDWARE\DESCRIPTION\System\BIOS`'s `SystemManufacturer` and
/// `SystemProductName` → "LENOVO 21CB", without firmware placeholders.
pub fn model(manufacturer: Option<&str>, product: Option<&str>) -> Option<String> {
    let real = |s: Option<&str>| {
        s.map(str::trim)
            .filter(|s| !PLACEHOLDERS.contains(&s.to_ascii_lowercase().as_str()) && s.len() <= 64)
            .map(str::to_string)
    };
    match (real(manufacturer), real(product)) {
        (Some(m), Some(p)) if p.to_ascii_lowercase().starts_with(&m.to_ascii_lowercase()) => Some(p),
        (Some(m), Some(p)) => Some(format!("{m} {p}")),
        (None, Some(p)) => Some(p),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(
            os_version(Some("Windows 10 Pro"), Some("24H2"), Some(26100), Some(2314)).as_deref(),
            Some("Windows 11 Pro 24H2 (26100.2314)")
        );
        assert_eq!(
            os_version(Some("Windows 10 Home"), Some("22H2"), Some(19045), None).as_deref(),
            Some("Windows 10 Home 22H2 (19045)")
        );
        assert_eq!(
            os_version(None, None, Some(22631), Some(1)).as_deref(),
            Some("Windows 11 (22631.1)")
        );
        assert_eq!(os_version(Some("Windows 10 Pro"), None, None, None), None);
    }

    #[test]
    fn models() {
        assert_eq!(model(Some("LENOVO"), Some("21CB")).as_deref(), Some("LENOVO 21CB"));
        assert_eq!(
            model(
                Some("Microsoft Corporation"),
                Some("Microsoft Corporation Surface Laptop")
            )
            .as_deref(),
            Some("Microsoft Corporation Surface Laptop")
        );
        assert_eq!(model(Some("System manufacturer"), Some("System Product Name")), None);
        assert_eq!(model(None, Some("Virtual Machine")).as_deref(), Some("Virtual Machine"));
        assert_eq!(model(Some("Dell Inc."), Some("To be filled by O.E.M.")), None);
    }
}
