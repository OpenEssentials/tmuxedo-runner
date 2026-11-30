//! A Windows console as `tmuxedo attach` needs it (docs/design/windows.md
//! §19.6 leftovers): the mode bits for raw input with virtual-terminal
//! sequences, and the visible window's size. Pure logic, tested on every
//! OS; `windows.rs` reads and sets the modes.

// Console mode bits (wincon.h).
pub const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
pub const ENABLE_LINE_INPUT: u32 = 0x0002;
pub const ENABLE_ECHO_INPUT: u32 = 0x0004;
pub const ENABLE_WINDOW_INPUT: u32 = 0x0008;
pub const ENABLE_MOUSE_INPUT: u32 = 0x0010;
pub const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;
pub const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;
pub const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
pub const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
pub const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
pub const DISABLE_NEWLINE_AUTO_RETURN: u32 = 0x0008;

/// Raw input, as `cfmakeraw` is on Unix: no line editing, no echo, Ctrl+C
/// as a byte (not a signal), keys as VT sequences, and no quick-edit
/// selection freezing the stream on a stray click.
pub fn raw_input_mode(orig: u32) -> u32 {
    let off = ENABLE_PROCESSED_INPUT
        | ENABLE_LINE_INPUT
        | ENABLE_ECHO_INPUT
        | ENABLE_MOUSE_INPUT
        | ENABLE_QUICK_EDIT_MODE
        | ENABLE_WINDOW_INPUT;
    (orig & !off) | ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_EXTENDED_FLAGS
}

/// Output that interprets the pane's VT sequences and leaves line endings
/// to them.
pub fn vt_output_mode(orig: u32) -> u32 {
    orig | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN
}

/// (cols, rows) of the visible window (`srWindow`, inclusive corners);
/// None for an empty or inverted one.
pub fn window_size(left: i16, top: i16, right: i16, bottom: i16) -> Option<(u16, u16)> {
    let cols = i32::from(right) - i32::from(left) + 1;
    let rows = i32::from(bottom) - i32::from(top) + 1;
    if cols <= 0 || rows <= 0 {
        return None;
    }
    Some((u16::try_from(cols).ok()?, u16::try_from(rows).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_input_drops_editing_and_signals_and_adds_vt() {
        // The usual cooked mode of a console (0x1f7).
        let cooked = 0x1f7;
        let raw = raw_input_mode(cooked);
        for bit in [
            ENABLE_PROCESSED_INPUT,
            ENABLE_LINE_INPUT,
            ENABLE_ECHO_INPUT,
            ENABLE_QUICK_EDIT_MODE,
            ENABLE_MOUSE_INPUT,
        ] {
            assert_eq!(raw & bit, 0, "{bit:#x} still set");
        }
        assert_ne!(raw & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
        assert_ne!(raw & ENABLE_EXTENDED_FLAGS, 0);
        // Insert mode and other bits are left as they were.
        assert_eq!(raw & 0x20, cooked & 0x20);
        let out = vt_output_mode(0x3);
        assert_eq!(
            out,
            0x3 | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN
        );
    }

    #[test]
    fn the_visible_window_is_the_size() {
        assert_eq!(window_size(0, 0, 119, 29), Some((120, 30)));
        // Scrolled down a long buffer: only the window counts.
        assert_eq!(window_size(0, 9000, 79, 9023), Some((80, 24)));
        assert_eq!(window_size(5, 5, 4, 10), None);
        assert_eq!(window_size(0, 0, 0, 0), Some((1, 1)));
    }
}
