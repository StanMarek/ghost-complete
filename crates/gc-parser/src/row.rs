//! Which cells of the cursor's row show something.

/// Lets the proxy draw after the cursor without covering a right prompt.
/// A cell counts as taken unless it is known to be blank.
#[derive(Debug)]
pub(crate) struct Row {
    taken: Vec<bool>,
}

impl Row {
    pub(crate) fn blank(cols: u16) -> Self {
        Self {
            taken: vec![false; cols.into()],
        }
    }

    /// For a row the cursor came to that may have anything on it.
    pub(crate) fn unknown(cols: u16) -> Self {
        Self {
            taken: vec![true; cols.into()],
        }
    }

    /// Mark `n` cells from `col` as blank or not.
    pub(crate) fn fill(&mut self, col: u16, n: u16, taken: bool) {
        let end = usize::from(col.saturating_add(n)).min(self.taken.len());
        if let Some(cells) = self.taken.get_mut(col.into()..end) {
            cells.fill(taken);
        }
    }

    /// ICH: what is at `col` and after it moves right.
    pub(crate) fn insert(&mut self, col: u16, n: u16) {
        if let Some(cells) = self.taken.get_mut(col.into()..) {
            let n = usize::from(n).min(cells.len());
            cells.rotate_right(n);
            cells[..n].fill(false);
        }
    }

    /// DCH: what is after the `n` cells moves left.
    pub(crate) fn delete(&mut self, col: u16, n: u16) {
        if let Some(cells) = self.taken.get_mut(col.into()..) {
            let n = usize::from(n).min(cells.len());
            cells.rotate_left(n);
            let kept = cells.len() - n;
            cells[kept..].fill(false);
        }
    }

    /// Blank cells from `col` up to the next one that is taken.
    pub(crate) fn free_from(&self, col: u16) -> u16 {
        let cells = self.taken.iter().skip(col.into());
        cells.take_while(|taken| !**taken).count() as u16
    }
}

#[cfg(test)]
mod tests {
    use crate::TerminalParser;

    /// Free cells after the cursor, 20 columns wide.
    fn free(output: &str) -> u16 {
        let mut parser = TerminalParser::new(5, 20);
        parser.process_bytes(output.as_bytes());
        parser.state().free_cells_after_cursor()
    }

    /// `$ ` with `main` at the right, as zsh draws it.
    const PROMPT: &str = "\r\x1b[J$ \x1b[K\x1b[13C main\r\x1b[2C";

    #[test]
    fn stops_at_a_right_prompt() {
        assert_eq!(free("\r\x1b[J$ "), 18);
        assert_eq!(free(PROMPT), 14);
        assert_eq!(free(&format!("{PROMPT}git")), 11);
        // zsh deletes by overwriting with a space.
        assert_eq!(free(&format!("{PROMPT}git\x08 \x08")), 12);
        // It takes the right prompt away when the line gets close.
        assert_eq!(free(&format!("{PROMPT}git\x1b[K")), 15);
        // The cursor isn't at the end of the line.
        assert_eq!(free(&format!("{PROMPT}git\x08")), 0);
    }

    #[test]
    fn follows_edits_of_the_row() {
        assert_eq!(free(&format!("{PROMPT}\x1b[3@")), 17);
        assert_eq!(free(&format!("{PROMPT}\x1b[4P")), 10);
        assert_eq!(free("$ abc\x08\x08\x08\x1b[3X"), 18);
        assert_eq!(free("$ abc\x1b[2K"), 15);
        assert_eq!(free("日本"), 16);
    }

    #[test]
    fn knows_which_rows_below_are_blank() {
        // A prompt with two lines, and output at the bottom of the screen.
        assert_eq!(free("\r\x1b[Jdir\r\n$ "), 18);
        assert_eq!(free("\r\n\n\n\n\n$ "), 18);
        // Going back down over the line with the right prompt.
        assert_eq!(free(&format!("\x1b[Jdir\n{PROMPT}\x1b[A\r\n\x1b[2C")), 0);
    }

    #[test]
    fn a_background_makes_blanks_visible() {
        let segment = |on: &str| format!("\r\x1b[J$ \x1b[12C{on}  main\x1b[m\r\x1b[2C");
        assert_eq!(free(&segment("")), 14);
        for on in [
            "\x1b[7m",
            "\x1b[48;5;4m",
            "\x1b[1;48:2::1:2:3m",
            "\x1b[104m",
        ] {
            assert_eq!(free(&segment(on)), 12, "{on:?}");
        }
        // Not a background: a foreground with these numbers in it.
        for on in [
            "\x1b[38;5;44m",
            "\x1b[38;2;7;44;48m",
            "\x1b[44;49m",
            "\x1b[7;27m",
        ] {
            assert_eq!(free(&segment(on)), 14, "{on:?}");
        }
        assert_eq!(free("\r\x1b[J$ \x1b[44m\x1b[K\x1b[m"), 0);
    }

    #[test]
    fn says_none_when_the_row_is_unknown() {
        assert_eq!(free("$ a\r\nlist\x1b[A"), 0);
        assert_eq!(free("$ a\r\nlist\x1b[A\r\x1b[J$ a"), 17);
        // The cursor is at the edge.
        assert_eq!(free(&"x".repeat(20)), 0);
        assert_eq!(free(&format!("\x1b[J{}", "x".repeat(22))), 18);
        let mut parser = TerminalParser::new(5, 20);
        parser.process_bytes(b"$ ");
        parser.state_mut().update_dimensions(5, 30);
        assert_eq!(parser.state().free_cells_after_cursor(), 0);
    }
}
