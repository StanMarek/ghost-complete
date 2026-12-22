//! Ghost text: the rest of the line, shown after the cursor.
//!
//! It is drawn and erased relative to the cursor, which has to be where the
//! text was drawn. That holds until the shell prints something, so erase it
//! right before.

use std::io::Write;

use crate::ansi;
use crate::util::truncate_with_ellipsis;

/// The part of `text` that fits in `free_cells`, and its width. `None` if
/// that would be too little to be of use.
///
/// One cell stays free: a right prompt needs a gap, and at the edge the
/// terminal could wrap.
pub fn fit_ghost_text(text: &str, free_cells: u16) -> Option<(String, u16)> {
    let max = usize::from(free_cells.saturating_sub(1));
    let (shown, width) = truncate_with_ellipsis(text, max);
    (width > 0 && shown != "…").then_some((shown, width as u16))
}

/// Draw `text` of `width` cells after the cursor, over older text of
/// `old_width` cells. An empty `text` only erases. The cursor stays.
pub fn draw_ghost_text(buf: &mut Vec<u8>, text: &str, width: u16, style: &[u8], old_width: u16) {
    if width == 0 && old_width == 0 {
        return;
    }
    // Also saves the style that the shell writes in.
    ansi::save_cursor(buf);
    ansi::reset(buf);
    if width > 0 {
        buf.extend_from_slice(style);
        buf.extend_from_slice(text.as_bytes());
        ansi::reset(buf);
    }
    if old_width > width {
        // ECH leaves no trailing spaces for a selection to pick up.
        let _ = write!(buf, "\x1b[{}X", old_width - width);
    }
    ansi::restore_cursor(buf);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_before_the_edge() {
        let fit = |text, free| fit_ghost_text(text, free).map(|(text, _)| text);
        assert_eq!(fit(" status", 8).as_deref(), Some(" status"));
        assert_eq!(fit(" status", 7).as_deref(), Some(" stat…"));
        assert_eq!(fit("日本", 4).as_deref(), Some("日…"));
        assert_eq!(fit("status", 2), None);
        assert_eq!(fit("status", 1), None);
        assert_eq!(fit("status", 0), None);
        assert_eq!(fit("", 9), None);
    }

    #[test]
    fn leaves_nothing_of_the_older_text() {
        let draw = |text: &str, old| {
            let mut buf = Vec::new();
            draw_ghost_text(&mut buf, text, text.len() as u16, b"\x1b[2m", old);
            String::from_utf8(buf).unwrap()
        };
        assert_eq!(draw("tus", 0), "\x1b7\x1b[0m\x1b[2mtus\x1b[0m\x1b8");
        assert_eq!(draw("tus", 5), "\x1b7\x1b[0m\x1b[2mtus\x1b[0m\x1b[2X\x1b8");
        assert_eq!(draw("", 5), "\x1b7\x1b[0m\x1b[5X\x1b8");
        assert_eq!(draw("", 0), "");
    }
}
