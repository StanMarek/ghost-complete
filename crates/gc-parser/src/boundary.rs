//! Whether output ends within an escape sequence or a character.

/// Chunks of output end anywhere. Whoever writes something of their own
/// between two of them would break what the chunk began.
#[derive(Debug, Default)]
pub(crate) struct Boundary {
    within: Within,
    /// Continuation bytes that the last UTF-8 character still lacks.
    missing: u8,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Within {
    #[default]
    Text,
    Escape,
    Csi,
    Osc,
    /// DCS, SOS, PM and APC.
    String,
}

impl Boundary {
    pub(crate) fn is_at_end(&self) -> bool {
        self.within == Within::Text && self.missing == 0
    }

    pub(crate) fn advance(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        loop {
            if self.within == Within::Text {
                let Some(esc) = rest.iter().position(|b| *b == 0x1b) else {
                    break;
                };
                self.within = Within::Escape;
                rest = &rest[esc + 1..];
            }
            let Some((byte, after)) = rest.split_first() else {
                break;
            };
            self.within = self.within.after(*byte);
            rest = after;
        }
        // An unfinished character has at most 3 bytes.
        for byte in &bytes[bytes.len().saturating_sub(4)..] {
            self.missing = match byte {
                0x80..=0xbf => self.missing.saturating_sub(1),
                0xc0..=0xdf => 1,
                0xe0..=0xef => 2,
                0xf0..=0xf7 => 3,
                _ => 0,
            };
        }
    }
}

impl Within {
    fn after(self, byte: u8) -> Self {
        match (self, byte) {
            (_, 0x1b) => Self::Escape,
            (_, 0x18 | 0x1a) => Self::Text,
            (Self::Escape, b'[') => Self::Csi,
            (Self::Escape, b']') => Self::Osc,
            (Self::Escape, b'P' | b'X' | b'^' | b'_') => Self::String,
            (Self::Escape, 0x30..=0x7e) => Self::Text,
            (Self::Csi, 0x40..=0x7e) => Self::Text,
            (Self::Osc, 0x07) => Self::Text,
            _ => self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_only_between_sequences_and_characters() {
        let output = "a\x1b[1;32mż中🎉\x1b]0;tit\u{142}e\x07\x1b(B\x1bPq#\x07\x1b\\\x1b7b";
        // Where something may be written, by byte.
        let whole: Vec<bool> = {
            let mut parts = vec!["a", "\x1b[1;32m", "ż", "中", "🎉"];
            parts.extend(["\x1b]0;tit\u{142}e\x07", "\x1b(B", "\x1bPq#\x07\x1b\\"]);
            parts.extend(["\x1b7", "b"]);
            assert_eq!(parts.concat(), output);
            let ends = parts.iter().scan(0, |end, part| {
                *end += part.len();
                Some(*end)
            });
            let ends: Vec<usize> = ends.collect();
            (1..=output.len()).map(|n| ends.contains(&n)).collect()
        };
        let mut by_byte = Boundary::default();
        for (n, is_end) in whole.iter().enumerate() {
            by_byte.advance(&output.as_bytes()[n..=n]);
            assert_eq!(by_byte.is_at_end(), *is_end, "after byte {n}");
            let mut at_once = Boundary::default();
            at_once.advance(&output.as_bytes()[..=n]);
            assert_eq!(at_once.is_at_end(), *is_end, "up to byte {n}");
        }
    }
}
