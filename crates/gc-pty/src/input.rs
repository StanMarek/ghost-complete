/// Minimal key event parser for raw terminal stdin bytes.
///
/// Parses known sequences (arrows, PageUp/PageDown, Home/End, Tab, Enter, Escape,
/// Ctrl+Space, Ctrl+/, Ctrl+A through Ctrl+Z, and the bindable [`Chord`]s) and
/// passes through everything else as Raw bytes.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrowDir {
    Up,
    Down,
    Left,
    Right,
}

/// A key that exists only to be bound in `[keybindings]`; unbound, it means
/// nothing to the proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chord {
    ShiftTab,
    /// Alt plus a printable ASCII character, `\r` (Enter) or `\x7f` (Backspace).
    Alt(char),
    CtrlArrow(ArrowDir),
    AltArrow(ArrowDir),
    /// F1 to F12.
    F(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyEvent {
    Tab,
    Enter,
    Escape,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    /// SS3-encoded cursor keys (`ESC O A`..`ESC O D`), which terminals send in
    /// place of the CSI forms while DECCKM (DECSET 1, application cursor keys)
    /// is enabled. Kept distinct from the CSI variants so the encoding survives
    /// the round trip to the wrapped program — see `KeyEvent::canonical`.
    ArrowUpSs3,
    ArrowDownSs3,
    ArrowLeftSs3,
    ArrowRightSs3,
    PageUp,
    PageDown,
    Home,
    HomeCsiTilde,
    HomeCsi7Tilde,
    HomeSs3,
    End,
    EndCsiTilde,
    EndCsi8Tilde,
    EndSs3,
    CtrlSpace,
    CtrlSlash,
    Ctrl(char),
    Backspace,
    Printable(char),
    /// Cursor Position Report response (CSI row;col R) — 1-indexed.
    CursorPositionReport(u16, u16),
    /// A bindable key together with the bytes the terminal sent for it. Several
    /// encodings map to one chord, so the bytes are kept for forwarding.
    /// Bindings carry no bytes; compare with [`KeyEvent::is_same_key`].
    Chord(Chord, Vec<u8>),
    /// Unknown bytes — forward verbatim to PTY.
    Raw(Vec<u8>),
}

impl KeyEvent {
    /// Fold terminal-specific cursor-key encodings onto their canonical form.
    ///
    /// DECCKM (DECSET 1) makes the terminal send arrows as SS3 (`ESC O A`)
    /// rather than CSI (`ESC [ A`). Both are the same logical key, and
    /// `[keybindings]` names logical keys (`arrow_up`), so binding comparisons
    /// must ignore the encoding.
    ///
    /// Byte forwarding must NOT use this: pass the original event to
    /// `key_to_bytes` so the wrapped program receives the same encoding the
    /// terminal sent. Rewriting SS3 to CSI breaks any program that binds only
    /// the terminfo `kcud1`/`kcuu1` (SS3) forms.
    pub fn canonical(&self) -> &KeyEvent {
        match self {
            KeyEvent::ArrowUpSs3 => &KeyEvent::ArrowUp,
            KeyEvent::ArrowDownSs3 => &KeyEvent::ArrowDown,
            KeyEvent::ArrowLeftSs3 => &KeyEvent::ArrowLeft,
            KeyEvent::ArrowRightSs3 => &KeyEvent::ArrowRight,
            KeyEvent::HomeCsiTilde | KeyEvent::HomeCsi7Tilde | KeyEvent::HomeSs3 => &KeyEvent::Home,
            KeyEvent::EndCsiTilde | KeyEvent::EndCsi8Tilde | KeyEvent::EndSs3 => &KeyEvent::End,
            other => other,
        }
    }

    /// Whether both events name the same logical key, whatever its encoding.
    pub fn is_same_key(&self, other: &KeyEvent) -> bool {
        match (self, other) {
            (KeyEvent::Chord(a, _), KeyEvent::Chord(b, _)) => a == b,
            _ => self.canonical() == other.canonical(),
        }
    }
}

/// Parse a buffer of raw stdin bytes into key events.
///
/// One read() call can contain multiple keystrokes (e.g. fast typing or
/// paste). This returns them all in order.
pub fn parse_keys(buf: &[u8]) -> Vec<KeyEvent> {
    let mut events = Vec::new();
    let mut i = 0;

    while i < buf.len() {
        match buf[i] {
            0x00 => {
                events.push(KeyEvent::CtrlSpace);
                i += 1;
            }
            0x1F => {
                events.push(KeyEvent::CtrlSlash);
                i += 1;
            }
            0x09 => {
                events.push(KeyEvent::Tab);
                i += 1;
            }
            0x0D => {
                events.push(KeyEvent::Enter);
                i += 1;
            }
            0x7F => {
                events.push(KeyEvent::Backspace);
                i += 1;
            }
            0x1B => {
                // Escape or CSI sequence
                if i + 2 < buf.len() && buf[i + 1] == b'[' {
                    match buf[i + 2] {
                        b'A' => {
                            events.push(KeyEvent::ArrowUp);
                            i += 3;
                        }
                        b'B' => {
                            events.push(KeyEvent::ArrowDown);
                            i += 3;
                        }
                        b'C' => {
                            events.push(KeyEvent::ArrowRight);
                            i += 3;
                        }
                        b'D' => {
                            events.push(KeyEvent::ArrowLeft);
                            i += 3;
                        }
                        b'H' => {
                            events.push(KeyEvent::Home);
                            i += 3;
                        }
                        b'F' => {
                            events.push(KeyEvent::End);
                            i += 3;
                        }
                        b'1' if i + 3 < buf.len() && buf[i + 3] == b'~' => {
                            events.push(KeyEvent::HomeCsiTilde);
                            i += 4;
                        }
                        b'4' if i + 3 < buf.len() && buf[i + 3] == b'~' => {
                            events.push(KeyEvent::EndCsiTilde);
                            i += 4;
                        }
                        b'5' if i + 3 < buf.len() && buf[i + 3] == b'~' => {
                            events.push(KeyEvent::PageUp);
                            i += 4;
                        }
                        b'6' if i + 3 < buf.len() && buf[i + 3] == b'~' => {
                            events.push(KeyEvent::PageDown);
                            i += 4;
                        }
                        b'7' if i + 3 < buf.len() && buf[i + 3] == b'~' => {
                            events.push(KeyEvent::HomeCsi7Tilde);
                            i += 4;
                        }
                        b'8' if i + 3 < buf.len() && buf[i + 3] == b'~' => {
                            events.push(KeyEvent::EndCsi8Tilde);
                            i += 4;
                        }
                        _ => {
                            // Unknown CSI — find end and pass through as Raw
                            let start = i;
                            i += 2; // skip ESC [
                                    // CSI params: bytes in 0x30-0x3F, intermediates: 0x20-0x2F
                                    // Final byte: 0x40-0x7E
                                    // Anything else (a control byte, a new
                                    // ESC) ends the sequence without being
                                    // part of it.
                            while i < buf.len() && is_csi_param(buf[i]) {
                                i += 1;
                            }
                            if i < buf.len() && (0x40..=0x7E).contains(&buf[i]) {
                                let final_byte = buf[i];
                                i += 1; // consume final byte
                                        // Check for CPR response: CSI {row};{col} R
                                if final_byte == b'R' {
                                    if let Some((row, col)) = parse_cpr(&buf[start + 2..i - 1]) {
                                        events.push(KeyEvent::CursorPositionReport(row, col));
                                        continue;
                                    }
                                }
                                if let Some(chord) =
                                    chord_from_csi(&buf[start + 2..i - 1], final_byte)
                                {
                                    events.push(KeyEvent::Chord(chord, buf[start..i].to_vec()));
                                    continue;
                                }
                            }
                            events.push(KeyEvent::Raw(buf[start..i].to_vec()));
                        }
                    }
                } else if i + 2 < buf.len() && buf[i + 1] == b'O' {
                    // SS3 sequences — terminals send these for arrows and
                    // Home/End while DECCKM (DECSET 1) is on.
                    match buf[i + 2] {
                        b'A' => {
                            events.push(KeyEvent::ArrowUpSs3);
                            i += 3;
                        }
                        b'B' => {
                            events.push(KeyEvent::ArrowDownSs3);
                            i += 3;
                        }
                        b'C' => {
                            events.push(KeyEvent::ArrowRightSs3);
                            i += 3;
                        }
                        b'D' => {
                            events.push(KeyEvent::ArrowLeftSs3);
                            i += 3;
                        }
                        b'H' => {
                            events.push(KeyEvent::HomeSs3);
                            i += 3;
                        }
                        b'F' => {
                            events.push(KeyEvent::EndSs3);
                            i += 3;
                        }
                        f @ b'P'..=b'S' => {
                            let chord = Chord::F(f - b'P' + 1);
                            events.push(KeyEvent::Chord(chord, buf[i..i + 3].to_vec()));
                            i += 3;
                        }
                        _ => {
                            events.push(KeyEvent::Raw(buf[i..i + 3].to_vec()));
                            i += 3;
                        }
                    }
                } else if i + 1 == buf.len() {
                    // Standalone ESC at end of buffer
                    events.push(KeyEvent::Escape);
                    i += 1;
                } else if i + 1 < buf.len() && buf[i + 1] != b'[' && buf[i + 1] != b'O' {
                    // ESC followed by something that's not [ or O (Alt+key)
                    let bytes = buf[i..i + 2].to_vec();
                    events.push(match alt_chord(buf[i + 1]) {
                        Some(chord) => KeyEvent::Chord(chord, bytes),
                        None => KeyEvent::Raw(bytes),
                    });
                    i += 2;
                } else {
                    // ESC [ or ESC O but buffer too short — treat as raw
                    events.push(KeyEvent::Raw(buf[i..].to_vec()));
                    i = buf.len();
                }
            }
            b if (0x01..=0x08).contains(&b)
                || (0x0A..=0x0C).contains(&b)
                || (0x0E..=0x1A).contains(&b) =>
            {
                events.push(KeyEvent::Ctrl((b + 0x60) as char));
                i += 1;
            }
            b if (0x20..=0x7E).contains(&b) => {
                events.push(KeyEvent::Printable(b as char));
                i += 1;
            }
            _ => {
                // Control char or high byte — pass through
                events.push(KeyEvent::Raw(vec![buf[i]]));
                i += 1;
            }
        }
    }

    events
}

/// CSI parameter (0x30-0x3F) and intermediate (0x20-0x2F) bytes.
fn is_csi_param(b: u8) -> bool {
    (0x20..0x40).contains(&b)
}

/// Characters that follow ESC in an escape sequence of the terminal's own, so
/// `ESC <c>` can't be told apart from Alt+c: CSI `[`, OSC `]`, ST `\`, PM `^`,
/// APC `_`. (`O`, `P` and `X` also qualify, but key names have no upper case.)
pub(crate) const ALT_AMBIGUOUS: &[char] = &['[', ']', '\\', '^', '_'];

fn alt_chord(b: u8) -> Option<Chord> {
    let c = b as char;
    if ALT_AMBIGUOUS.contains(&c) || matches!(c, 'O' | 'P' | 'X') {
        return None;
    }
    matches!(b, 0x20..=0x7F | b'\r').then_some(Chord::Alt(c))
}

/// The legacy (xterm) encodings only. The kitty keyboard protocol's `CSI u`
/// forms stay `Raw`: a program that turns it on wants to read those itself.
fn chord_from_csi(params: &[u8], final_byte: u8) -> Option<Chord> {
    if final_byte == b'~' {
        return match params {
            b"11" => Some(Chord::F(1)),
            b"12" => Some(Chord::F(2)),
            b"13" => Some(Chord::F(3)),
            b"14" => Some(Chord::F(4)),
            b"15" => Some(Chord::F(5)),
            b"17" => Some(Chord::F(6)),
            b"18" => Some(Chord::F(7)),
            b"19" => Some(Chord::F(8)),
            b"20" => Some(Chord::F(9)),
            b"21" => Some(Chord::F(10)),
            b"23" => Some(Chord::F(11)),
            b"24" => Some(Chord::F(12)),
            _ => None,
        };
    }
    if final_byte == b'Z' && params.is_empty() {
        return Some(Chord::ShiftTab);
    }
    let dir = match final_byte {
        b'A' => ArrowDir::Up,
        b'B' => ArrowDir::Down,
        b'C' => ArrowDir::Right,
        b'D' => ArrowDir::Left,
        _ => return None,
    };
    match params {
        b"1;3" => Some(Chord::AltArrow(dir)),
        b"1;5" => Some(Chord::CtrlArrow(dir)),
        _ => None,
    }
}

#[derive(Debug, Default)]
pub struct KeyParser {
    pending: Vec<u8>,
}

impl KeyParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn parse(&mut self, buf: &[u8]) -> Vec<KeyEvent> {
        let mut combined = Vec::with_capacity(self.pending.len() + buf.len());
        combined.extend_from_slice(&self.pending);
        combined.extend_from_slice(buf);

        let complete = incomplete_escape_suffix_start(&combined).unwrap_or(combined.len());
        let keys = parse_keys(&combined[..complete]);
        self.pending = combined.split_off(complete);
        keys
    }

    /// Hand back the bytes held as the start of an incomplete sequence.
    pub fn take_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

fn incomplete_escape_suffix_start(buf: &[u8]) -> Option<usize> {
    let esc = buf.iter().rposition(|&b| b == 0x1B)?;
    let suffix = &buf[esc..];

    match suffix {
        [0x1B, b'['] | [0x1B, b'O'] => Some(esc),
        [0x1B, b'[', rest @ ..] => {
            if rest.iter().all(|b| is_csi_param(*b)) {
                Some(esc)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Parse a CPR parameter slice like b"15;1" into (row, col).
/// Returns None if the format doesn't match.
fn parse_cpr(params: &[u8]) -> Option<(u16, u16)> {
    let s = std::str::from_utf8(params).ok()?;
    let (row_s, col_s) = s.split_once(';')?;
    let row = row_s.parse::<u16>().ok()?;
    let col = col_s.parse::<u16>().ok()?;
    Some((row, col))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_printable_chars() {
        let events = parse_keys(b"abc");
        assert_eq!(
            events,
            vec![
                KeyEvent::Printable('a'),
                KeyEvent::Printable('b'),
                KeyEvent::Printable('c'),
            ]
        );
    }

    #[test]
    fn test_tab() {
        let events = parse_keys(b"\x09");
        assert_eq!(events, vec![KeyEvent::Tab]);
    }

    #[test]
    fn test_enter() {
        let events = parse_keys(b"\x0D");
        assert_eq!(events, vec![KeyEvent::Enter]);
    }

    #[test]
    fn test_backspace() {
        let events = parse_keys(b"\x7F");
        assert_eq!(events, vec![KeyEvent::Backspace]);
    }

    #[test]
    fn test_ctrl_space() {
        let events = parse_keys(b"\x00");
        assert_eq!(events, vec![KeyEvent::CtrlSpace]);
    }

    #[test]
    fn test_arrow_keys_csi() {
        assert_eq!(parse_keys(b"\x1B[A"), vec![KeyEvent::ArrowUp]);
        assert_eq!(parse_keys(b"\x1B[B"), vec![KeyEvent::ArrowDown]);
        assert_eq!(parse_keys(b"\x1B[C"), vec![KeyEvent::ArrowRight]);
        assert_eq!(parse_keys(b"\x1B[D"), vec![KeyEvent::ArrowLeft]);
    }

    #[test]
    fn test_page_up_csi_tilde() {
        assert_eq!(parse_keys(b"\x1B[5~"), vec![KeyEvent::PageUp]);
    }

    #[test]
    fn test_page_down_csi_tilde() {
        assert_eq!(parse_keys(b"\x1B[6~"), vec![KeyEvent::PageDown]);
    }

    #[test]
    fn test_home_csi_letter() {
        assert_eq!(parse_keys(b"\x1B[H"), vec![KeyEvent::Home]);
    }

    #[test]
    fn test_end_csi_letter() {
        assert_eq!(parse_keys(b"\x1B[F"), vec![KeyEvent::End]);
    }

    #[test]
    fn test_home_csi_tilde_synonym() {
        assert_eq!(parse_keys(b"\x1B[1~"), vec![KeyEvent::HomeCsiTilde]);
        assert_eq!(parse_keys(b"\x1B[7~"), vec![KeyEvent::HomeCsi7Tilde]);
    }

    #[test]
    fn test_end_csi_tilde_synonym() {
        assert_eq!(parse_keys(b"\x1B[4~"), vec![KeyEvent::EndCsiTilde]);
        assert_eq!(parse_keys(b"\x1B[8~"), vec![KeyEvent::EndCsi8Tilde]);
    }

    #[test]
    fn test_arrow_keys_ss3() {
        assert_eq!(parse_keys(b"\x1BOA"), vec![KeyEvent::ArrowUpSs3]);
        assert_eq!(parse_keys(b"\x1BOB"), vec![KeyEvent::ArrowDownSs3]);
        assert_eq!(parse_keys(b"\x1BOC"), vec![KeyEvent::ArrowRightSs3]);
        assert_eq!(parse_keys(b"\x1BOD"), vec![KeyEvent::ArrowLeftSs3]);
    }

    #[test]
    fn test_ss3_arrows_are_canonically_arrows() {
        assert_eq!(KeyEvent::ArrowUpSs3.canonical(), &KeyEvent::ArrowUp);
        assert_eq!(KeyEvent::ArrowDownSs3.canonical(), &KeyEvent::ArrowDown);
        assert_eq!(KeyEvent::ArrowLeftSs3.canonical(), &KeyEvent::ArrowLeft);
        assert_eq!(KeyEvent::ArrowRightSs3.canonical(), &KeyEvent::ArrowRight);
        assert_eq!(KeyEvent::HomeSs3.canonical(), &KeyEvent::Home);
        assert_eq!(KeyEvent::EndCsi8Tilde.canonical(), &KeyEvent::End);
        // Other keys are returned unchanged.
        assert_eq!(KeyEvent::Tab.canonical(), &KeyEvent::Tab);
    }

    #[test]
    fn test_home_ss3() {
        assert_eq!(parse_keys(b"\x1BOH"), vec![KeyEvent::HomeSs3]);
    }

    #[test]
    fn test_end_ss3() {
        assert_eq!(parse_keys(b"\x1BOF"), vec![KeyEvent::EndSs3]);
    }

    #[test]
    fn test_standalone_escape() {
        let events = parse_keys(b"\x1B");
        assert_eq!(events, vec![KeyEvent::Escape]);
    }

    #[test]
    fn test_unknown_csi_passthrough() {
        // ESC [ 1 ; 6 C (Ctrl+Shift+Right)
        let raw = b"\x1B[1;6C";
        let events = parse_keys(raw);
        assert_eq!(events.len(), 1);
        match &events[0] {
            KeyEvent::Raw(bytes) => assert_eq!(bytes, raw),
            other => panic!("expected Raw, got {:?}", other),
        }
    }

    #[test]
    fn test_paged_then_typed() {
        assert_eq!(
            parse_keys(b"\x1B[5~a"),
            vec![KeyEvent::PageUp, KeyEvent::Printable('a')]
        );
    }

    #[test]
    fn test_stateful_parser_buffers_split_page_up() {
        let mut parser = KeyParser::new();

        assert!(parser.parse(b"\x1B[5").is_empty());
        assert_eq!(parser.parse(b"~"), vec![KeyEvent::PageUp]);
    }

    #[test]
    fn test_stateful_parser_buffers_split_ss3_home() {
        let mut parser = KeyParser::new();

        assert!(parser.parse(b"\x1BO").is_empty());
        assert_eq!(parser.parse(b"H"), vec![KeyEvent::HomeSs3]);
    }

    #[test]
    fn test_stateful_parser_keeps_complete_prefix_before_split_sequence() {
        let mut parser = KeyParser::new();

        assert_eq!(parser.parse(b"a\x1B[6"), vec![KeyEvent::Printable('a')]);
        assert_eq!(
            parser.parse(b"~b"),
            vec![KeyEvent::PageDown, KeyEvent::Printable('b')]
        );
    }

    #[test]
    fn test_mixed_input() {
        // "a" then ArrowUp then "b"
        let events = parse_keys(b"a\x1B[Ab");
        assert_eq!(
            events,
            vec![
                KeyEvent::Printable('a'),
                KeyEvent::ArrowUp,
                KeyEvent::Printable('b'),
            ]
        );
    }

    #[test]
    fn test_empty_input() {
        let events = parse_keys(b"");
        assert!(events.is_empty());
    }

    #[test]
    fn test_cpr_response_parsed() {
        // CSI 15;1 R — cursor at row 15, col 1
        let events = parse_keys(b"\x1b[15;1R");
        assert_eq!(events, vec![KeyEvent::CursorPositionReport(15, 1)]);
    }

    #[test]
    fn test_cpr_response_large_values() {
        let events = parse_keys(b"\x1b[100;200R");
        assert_eq!(events, vec![KeyEvent::CursorPositionReport(100, 200)]);
    }

    #[test]
    fn test_cpr_mixed_with_typing() {
        // User types 'a', then CPR arrives, then user types 'b'
        let events = parse_keys(b"a\x1b[5;10Rb");
        assert_eq!(
            events,
            vec![
                KeyEvent::Printable('a'),
                KeyEvent::CursorPositionReport(5, 10),
                KeyEvent::Printable('b'),
            ]
        );
    }

    #[test]
    fn test_ctrl_slash() {
        let events = parse_keys(b"\x1F");
        assert_eq!(events, vec![KeyEvent::CtrlSlash]);
    }

    #[test]
    fn test_alt_key_passthrough() {
        assert_eq!(
            parse_keys(b"\x1Ba"),
            vec![KeyEvent::Chord(Chord::Alt('a'), b"\x1Ba".to_vec())]
        );
        // ESC + the start of a UTF-8 character is not a bindable key.
        assert_eq!(
            parse_keys("\x1Bż".as_bytes()),
            vec![KeyEvent::Raw(vec![0x1B, 0xC5]), KeyEvent::Raw(vec![0xBC])]
        );
        // String introducers are not Alt+key.
        assert_eq!(parse_keys(b"\x1B]"), vec![KeyEvent::Raw(b"\x1B]".to_vec())]);
    }

    #[test]
    fn test_chord_encodings() {
        let cases: &[(&[u8], Chord)] = &[
            (b"\x1B[Z", Chord::ShiftTab),
            (b"\x1B.", Chord::Alt('.')),
            (b"\x1B\r", Chord::Alt('\r')),
            (b"\x1B\x7F", Chord::Alt('\x7F')),
            (b"\x1B[1;5A", Chord::CtrlArrow(ArrowDir::Up)),
            (b"\x1B[1;5B", Chord::CtrlArrow(ArrowDir::Down)),
            (b"\x1B[1;5C", Chord::CtrlArrow(ArrowDir::Right)),
            (b"\x1B[1;5D", Chord::CtrlArrow(ArrowDir::Left)),
            (b"\x1B[1;3A", Chord::AltArrow(ArrowDir::Up)),
            (b"\x1B[1;3D", Chord::AltArrow(ArrowDir::Left)),
            (b"\x1BOP", Chord::F(1)),
            (b"\x1BOS", Chord::F(4)),
            (b"\x1B[11~", Chord::F(1)),
            (b"\x1B[15~", Chord::F(5)),
            (b"\x1B[17~", Chord::F(6)),
            (b"\x1B[24~", Chord::F(12)),
        ];
        for (bytes, chord) in cases {
            assert_eq!(
                parse_keys(bytes),
                vec![KeyEvent::Chord(*chord, bytes.to_vec())],
                "{bytes:?}"
            );
        }
    }

    #[test]
    fn test_control_byte_ends_an_unfinished_csi() {
        // Alt+[ then Enter: Enter must not be swallowed into the sequence,
        // where it would wait for a final byte.
        let mut parser = KeyParser::new();
        assert!(parser.parse(b"\x1B[").is_empty());
        assert_eq!(
            parser.parse(b"\r"),
            vec![KeyEvent::Raw(b"\x1B[".to_vec()), KeyEvent::Enter]
        );
    }

    #[test]
    fn test_lone_escape_is_not_held_back() {
        let mut parser = KeyParser::new();
        assert_eq!(parser.parse(b"\x1B"), vec![KeyEvent::Escape]);
        assert_eq!(parser.parse(b"a"), vec![KeyEvent::Printable('a')]);
    }

    #[test]
    fn test_ctrl_letters() {
        assert_eq!(parse_keys(b"\x01"), vec![KeyEvent::Ctrl('a')]);
        assert_eq!(parse_keys(b"\x04"), vec![KeyEvent::Ctrl('d')]);
        assert_eq!(parse_keys(b"\x03"), vec![KeyEvent::Ctrl('c')]);
        assert_eq!(parse_keys(b"\x1A"), vec![KeyEvent::Ctrl('z')]);
    }

    #[test]
    fn test_ctrl_mixed_with_printable() {
        let events = parse_keys(b"a\x04b");
        assert_eq!(
            events,
            vec![
                KeyEvent::Printable('a'),
                KeyEvent::Ctrl('d'),
                KeyEvent::Printable('b'),
            ]
        );
    }
}
