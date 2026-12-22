/// Minimal key event parser for raw terminal stdin bytes.
///
/// Parses known sequences (arrows, PageUp/PageDown, Home/End, Tab, Enter, Escape,
/// Ctrl+Space, Ctrl+/, Ctrl+A through Ctrl+Z, and the bindable [`Chord`]s) and
/// passes through everything else as Raw bytes.
use std::time::Duration;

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
    /// Reply to an `OSC 11 ; ?` background query, as sent. Only recognised while
    /// a query is outstanding, see [`KeyParser::expect_background_reply`].
    BackgroundReport(Vec<u8>),
    /// Color-scheme report (`CSI ? 997 ; Ps n`), as sent.
    ColorSchemeReport(Vec<u8>),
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
    parse_keys_expecting(buf, false)
}

fn parse_keys_expecting(buf: &[u8], expect_background: bool) -> Vec<KeyEvent> {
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
                if expect_background {
                    if let BackgroundReply::Complete(len) = scan_background_reply(&buf[i..]) {
                        events.push(KeyEvent::BackgroundReport(buf[i..i + len].to_vec()));
                        i += len;
                        continue;
                    }
                }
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
                                if matches!(&buf[start + 2..i], b"?997;1n" | b"?997;2n") {
                                    events
                                        .push(KeyEvent::ColorSchemeReport(buf[start..i].to_vec()));
                                    continue;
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

/// What a buffer starting at an ESC holds of an `OSC 11` reply.
#[derive(Debug, PartialEq, Eq)]
enum BackgroundReply {
    /// A whole reply of this many bytes.
    Complete(usize),
    /// The start of one; the rest may still be coming.
    Partial,
    No,
}

const BACKGROUND_REPLY_PREFIX: &[u8] = b"\x1b]11;";

/// Longer than any color a terminal reports. Caps how much input can be held
/// back when what looked like a reply never ends.
const MAX_BACKGROUND_REPLY: usize = 64;

fn scan_background_reply(buf: &[u8]) -> BackgroundReply {
    let prefix = BACKGROUND_REPLY_PREFIX;
    if buf.len() < prefix.len() {
        return if prefix.starts_with(buf) {
            BackgroundReply::Partial
        } else {
            BackgroundReply::No
        };
    }
    if !buf.starts_with(prefix) {
        return BackgroundReply::No;
    }
    let color_len = buf[prefix.len()..]
        .iter()
        .take_while(|b| (0x20..0x7F).contains(*b))
        .count();
    let end = prefix.len() + color_len;
    if end > MAX_BACKGROUND_REPLY {
        return BackgroundReply::No;
    }
    match &buf[end..] {
        [0x07, ..] => BackgroundReply::Complete(end + 1),
        [0x1B, b'\\', ..] => BackgroundReply::Complete(end + 2),
        [] | [0x1B] => BackgroundReply::Partial,
        _ => BackgroundReply::No,
    }
}

/// How long after a background query a lone `ESC ]` is taken for the start of
/// the reply. It is also what Alt+] sends, and that must not get stuck in a
/// terminal that never answers.
const REPLY_START_WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
pub struct KeyParser {
    pending: Vec<u8>,
    /// Time since the background query whose reply is outstanding, if any.
    background_queried: Option<Duration>,
    /// The last read ended in a lone ESC, which was passed on at once.
    ended_in_escape: bool,
}

impl KeyParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Tell the parser whether a reply to an `OSC 11 ; ?` query may arrive, and
    /// how long ago the query was sent. Without one, the bytes of a reply are
    /// ordinary input.
    pub fn expect_background_reply(&mut self, queried: Option<Duration>) {
        self.background_queried = queried;
    }

    pub fn parse(&mut self, buf: &[u8]) -> Vec<KeyEvent> {
        let mut combined = Vec::with_capacity(self.pending.len() + buf.len());
        combined.extend_from_slice(&self.pending);
        combined.extend_from_slice(buf);

        let mut events = Vec::new();
        let after_escape = std::mem::take(&mut self.ended_in_escape);
        let expecting = self.background_queried.is_some();
        if expecting && after_escape {
            // The reply was split right after its ESC. That one is already on
            // its way to the shell, so what is left is the reply without it.
            let mut whole = vec![0x1B];
            whole.extend_from_slice(&combined);
            match scan_background_reply(&whole) {
                BackgroundReply::Complete(len) => {
                    events.push(KeyEvent::BackgroundReport(whole[1..len].to_vec()));
                    combined.drain(..len - 1);
                }
                BackgroundReply::Partial if self.may_hold_reply_start(whole.len()) => {
                    self.pending = combined;
                    self.ended_in_escape = true;
                    return events;
                }
                _ => {}
            }
        }

        let hold_from = expecting
            .then(|| self.partial_background_reply_start(&combined))
            .flatten()
            .or_else(|| incomplete_escape_suffix_start(&combined));
        // `pending` keeps its bytes until everything has been parsed: after a
        // panic, `take_pending` still has them.
        let held = hold_from.map(|start| combined.split_off(start));
        events.extend(parse_keys_expecting(&combined, expecting));
        self.pending = held.unwrap_or_default();
        self.ended_in_escape = self.pending.is_empty() && events.last() == Some(&KeyEvent::Escape);
        events
    }

    /// Where an unfinished background reply at the end of `buf` starts.
    fn partial_background_reply_start(&self, buf: &[u8]) -> Option<usize> {
        let start = (0..buf.len()).find(|&i| {
            buf[i] == 0x1B && scan_background_reply(&buf[i..]) == BackgroundReply::Partial
        })?;
        self.may_hold_reply_start(buf.len() - start)
            .then_some(start)
    }

    /// Whether to hold back `len` bytes that could be the start of a reply. A
    /// lone Escape never is.
    fn may_hold_reply_start(&self, len: usize) -> bool {
        match len {
            0 | 1 => false,
            2 => self
                .background_queried
                .is_some_and(|age| age <= REPLY_START_WINDOW),
            _ => true,
        }
    }

    /// Hand back the bytes held as the start of an incomplete sequence.
    pub fn take_pending(&mut self) -> Vec<u8> {
        self.ended_in_escape = false;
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

    // -- background color replies --

    fn expecting(queried: Duration) -> KeyParser {
        let mut parser = KeyParser::new();
        parser.expect_background_reply(Some(queried));
        parser
    }

    const REPLY_ST: &[u8] = b"\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\";
    const REPLY_BEL: &[u8] = b"\x1b]11;rgb:ffff/ffff/ffff\x07";

    #[test]
    fn background_reply_is_one_event_between_keys() {
        for reply in [REPLY_ST, REPLY_BEL] {
            let input = [b"a", reply, b"\x1b[A"].concat();
            assert_eq!(
                expecting(Duration::ZERO).parse(&input),
                vec![
                    KeyEvent::Printable('a'),
                    KeyEvent::BackgroundReport(reply.to_vec()),
                    KeyEvent::ArrowUp,
                ]
            );
        }
    }

    #[test]
    fn background_reply_is_ordinary_input_when_nobody_asked() {
        let events = KeyParser::new().parse(REPLY_ST);
        assert!(!events
            .iter()
            .any(|e| matches!(e, KeyEvent::BackgroundReport(_))));
        assert_eq!(forward(&events), REPLY_ST);
    }

    #[test]
    fn background_reply_survives_a_split_at_any_byte() {
        for reply in [REPLY_ST, REPLY_BEL] {
            for at in 1..reply.len() {
                let mut parser = expecting(Duration::ZERO);
                let mut events = parser.parse(&reply[..at]);
                events.extend(parser.parse(&reply[at..]));
                events.extend(parser.parse(b"x"));
                // Split after its first byte, the ESC has been passed on and
                // the rest is still recognised.
                let expected = if at == 1 {
                    vec![
                        KeyEvent::Escape,
                        KeyEvent::BackgroundReport(reply[1..].to_vec()),
                        KeyEvent::Printable('x'),
                    ]
                } else {
                    vec![
                        KeyEvent::BackgroundReport(reply.to_vec()),
                        KeyEvent::Printable('x'),
                    ]
                };
                assert_eq!(events, expected, "split at {at}");
            }
            // One byte per read.
            let mut parser = expecting(Duration::ZERO);
            let events: Vec<_> = reply.iter().flat_map(|b| parser.parse(&[*b])).collect();
            assert_eq!(forward(&events), reply);
            assert!(events.len() <= 2, "{events:?}");
        }
    }

    #[test]
    fn a_late_background_reply_is_recognised() {
        assert_eq!(
            expecting(Duration::from_secs(600)).parse(REPLY_ST),
            vec![KeyEvent::BackgroundReport(REPLY_ST.to_vec())]
        );
    }

    #[test]
    fn keys_are_not_held_back_while_a_reply_is_outstanding() {
        // A terminal that never answers.
        let mut parser = expecting(Duration::from_secs(5));
        assert_eq!(parser.parse(b"\x1b"), vec![KeyEvent::Escape]);
        assert_eq!(parser.parse(b"b"), vec![KeyEvent::Printable('b')]);
        assert_eq!(
            parser.parse(b"\x1b]"),
            vec![KeyEvent::Raw(b"\x1b]".to_vec())]
        );
        assert_eq!(parser.parse(b"1"), vec![KeyEvent::Printable('1')]);
        // Right after the query, Alt+] waits for the next key and no longer.
        let mut parser = expecting(Duration::ZERO);
        assert_eq!(parser.parse(b"\x1b]"), vec![]);
        assert_eq!(
            parser.parse(b"x"),
            vec![KeyEvent::Raw(b"\x1b]".to_vec()), KeyEvent::Printable('x')]
        );
    }

    #[test]
    fn what_is_not_a_background_reply_passes_unchanged() {
        let endless = [b"\x1b]11;".as_slice(), &[b'a'; 80]].concat();
        for input in [
            b"\x1b]10;rgb:0000/0000/0000\x07".as_slice(),
            b"\x1b]11;rgb:00\r",
            b"\x1b]11;rgb:00\x1b[A",
            b"\x1b]112\x07",
            b"\x1b\x1b]1x",
            &endless,
        ] {
            let mut parser = expecting(Duration::ZERO);
            let mut events: Vec<_> = input.iter().flat_map(|b| parser.parse(&[*b])).collect();
            events.extend(parser.parse(b"z"));
            assert_eq!(forward(&events), [input, b"z"].concat(), "{input:?}");
        }
    }

    #[test]
    fn color_scheme_reports_are_recognised() {
        for report in [b"\x1b[?997;1n", b"\x1b[?997;2n"] {
            assert_eq!(
                parse_keys(report),
                vec![KeyEvent::ColorSchemeReport(report.to_vec())]
            );
        }
        let other = b"\x1b[?997;3n";
        assert_eq!(parse_keys(other), vec![KeyEvent::Raw(other.to_vec())]);
    }

    fn forward(events: &[KeyEvent]) -> Vec<u8> {
        events
            .iter()
            .flat_map(crate::handler::key_to_bytes)
            .collect()
    }
}
