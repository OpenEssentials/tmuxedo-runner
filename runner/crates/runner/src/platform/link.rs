//! Symbolic links on Windows (a checkpoint restoring a link, windows.md
//! §19): the pure part, compiled and tested on every OS.

/// A link target as Windows wants it: the stored bytes as text (a target
/// that is not valid UTF-8 is refused), with `/` turned into `\` (a link
/// recorded on Unix and restored on Windows; Windows does not resolve
/// forward slashes in a link's target reliably). Empty is refused.
pub fn windows_target(target: &[u8]) -> std::io::Result<String> {
    let t = std::str::from_utf8(target)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "a link target that is not UTF-8"))?;
    if t.is_empty() || t.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "an empty link target",
        ));
    }
    Ok(t.replace('/', "\\"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_become_windows_paths() {
        assert_eq!(windows_target(b"../lib/a.txt").unwrap(), r"..\lib\a.txt");
        assert_eq!(windows_target(br"C:\x\y").unwrap(), r"C:\x\y");
        assert!(windows_target(b"").is_err());
        assert!(windows_target(b"a\0b").is_err());
        assert!(windows_target(&[0xff, 0xfe]).is_err());
    }
}
