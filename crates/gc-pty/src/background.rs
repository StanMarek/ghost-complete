//! `theme.preset = "auto"`: follow the terminal's background color.
//!
//! The proxy asks for the color with `OSC 11 ; ?` at startup and on config
//! reload, and turns on color-scheme reports (DECSET 2031) so that terminals
//! that have them say when to ask again. Until an answer arrives the theme is
//! the dark one, and nothing waits for it. The replies come in on stdin;
//! [`gc_parser::ColorQueries`] knows which are ours.

use std::io::Write;
use std::sync::Mutex;
use std::time::Duration;

use gc_config::Background;
use gc_parser::{CprOwner, TerminalParser};

use crate::crash;
use crate::handler::InputHandler;
use crate::input::KeyEvent;

const BACKGROUND_QUERY: &[u8] = b"\x1b]11;?\x07";
pub(crate) const SCHEME_REPORTS_ON: &[u8] = b"\x1b[?2031h";

/// Ask the terminal for its background color, unless a query is in flight.
pub(crate) fn query(parser: &Mutex<TerminalParser>) {
    query_using(parser, |bytes| {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(bytes).and_then(|()| stdout.flush())
    });
}

fn query_using(parser: &Mutex<TerminalParser>, write: impl FnOnce(&[u8]) -> std::io::Result<()>) {
    // The parser lock is released before stdout is taken, as everywhere else.
    let mut request = Vec::new();
    {
        let Ok(mut p) = parser.lock() else { return };
        let colors = p.state_mut().colors_mut();
        if !colors.is_watching_scheme() {
            colors.watch_scheme();
            crash::scheme_reports_enabled();
            request.extend_from_slice(SCHEME_REPORTS_ON);
        }
        if colors.begin_own_background_query() {
            request.extend_from_slice(BACKGROUND_QUERY);
        }
    }
    if request.is_empty() {
        return;
    }
    if let Err(e) = write(&request) {
        tracing::debug!("background query failed: {e}");
        if let Ok(mut p) = parser.lock() {
            p.state_mut().colors_mut().cancel_own_background_query();
        }
    }
}

/// Turn color-scheme reports off again if [`query`] turned them on, so that
/// they are not typed into whatever uses the terminal next.
pub(crate) fn stop_watching() {
    let bytes = crash::take_scheme_reports_off();
    if !bytes.is_empty() {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(bytes).and_then(|()| stdout.flush());
    }
}

/// Time since the background query whose reply is still outstanding.
pub(crate) fn awaiting_reply(parser: &Mutex<TerminalParser>) -> Option<Duration> {
    let mut p = parser.lock().ok()?;
    p.state_mut().colors_mut().awaiting_background()
}

/// Handle a color report from the terminal. Returns the bytes that a program
/// behind the proxy is waiting for (often none), or `None` if `key` is not
/// such a report.
pub(crate) fn handle_report<'k>(
    key: &'k KeyEvent,
    parser: &Mutex<TerminalParser>,
    handler: &Mutex<InputHandler>,
) -> Option<&'k [u8]> {
    handle_report_using(key, parser, handler, || query(parser))
}

fn handle_report_using<'k>(
    key: &'k KeyEvent,
    parser: &Mutex<TerminalParser>,
    handler: &Mutex<InputHandler>,
    requery: impl FnOnce(),
) -> Option<&'k [u8]> {
    match key {
        KeyEvent::BackgroundReport(reply) => {
            let owner = parser
                .lock()
                .ok()
                .and_then(|mut p| p.state_mut().colors_mut().claim_background_reply());
            if owner != Some(CprOwner::Ours) {
                return Some(reply);
            }
            match parse_reply(reply) {
                Some(background) => {
                    tracing::debug!(?background, "terminal background detected");
                    if let Ok(mut h) = handler.lock() {
                        h.set_background(background);
                    }
                }
                None => tracing::warn!(
                    "unexpected background color reply: {:?}",
                    String::from_utf8_lossy(reply)
                ),
            }
            Some(&[])
        }
        KeyEvent::ColorSchemeReport(report) => {
            let report_for = match parser.lock() {
                Ok(mut p) => p.state_mut().colors_mut().claim_scheme_report(),
                Err(_) => return Some(report),
            };
            // The report names the scheme the system prefers, which a terminal
            // with one fixed theme doesn't follow. Ask for the actual color.
            if report_for.proxy && handler.lock().is_ok_and(|h| h.follows_background()) {
                requery();
            }
            Some(if report_for.program { report } else { &[] })
        }
        _ => None,
    }
}

/// Dark or light, from `ESC ] 11 ; <color> <terminator>`, with or without the
/// ESC (see `KeyParser` on split replies).
fn parse_reply(reply: &[u8]) -> Option<Background> {
    let text = std::str::from_utf8(reply).ok()?;
    let color = text
        .trim_start_matches('\x1b')
        .strip_prefix("]11;")?
        .trim_end_matches(['\x07', '\x1b', '\\']);
    let [r, g, b] = parse_color(color)?;
    // Perceived brightness (ITU-R BT.601), on the gamma-encoded values.
    let luminance = 0.299 * r + 0.587 * g + 0.114 * b;
    Some(if luminance > 0.5 {
        Background::Light
    } else {
        Background::Dark
    })
}

/// An X11 color: `rgb:R/G/B` or `rgba:R/G/B/A` with one to four hex digits per
/// channel. Channels are scaled to 0..=1.
fn parse_color(color: &str) -> Option<[f32; 3]> {
    let channels = color
        .strip_prefix("rgb:")
        .or_else(|| color.strip_prefix("rgba:"))?;
    let mut channels = channels.split('/').map(|hex| {
        if !(1..=4).contains(&hex.len()) {
            return None;
        }
        let value = u16::from_str_radix(hex, 16).ok()?;
        let max = (1u32 << (4 * hex.len())) - 1;
        Some(f32::from(value) / max as f32)
    });
    Some([channels.next()??, channels.next()??, channels.next()??])
}

#[cfg(test)]
mod tests {
    use super::*;
    use gc_config::GhostConfig;

    fn parser() -> Mutex<TerminalParser> {
        Mutex::new(TerminalParser::new(24, 80))
    }

    fn auto_handler() -> Mutex<InputHandler> {
        let mut config = GhostConfig::default();
        config.theme.preset = gc_config::AUTO_PRESET.into();
        let mut handler =
            InputHandler::new(&[], gc_terminal::TerminalProfile::for_ghostty()).expect("handler");
        handler.set_auto_themes(crate::config_watch::build_auto_themes(&config).unwrap());
        Mutex::new(handler)
    }

    fn sent(parser: &Mutex<TerminalParser>) -> Vec<u8> {
        let mut out = Vec::new();
        query_using(parser, |b| {
            out.extend_from_slice(b);
            Ok(())
        });
        out
    }

    const LIGHT: &[u8] = b"\x1b]11;rgb:fdfd/f6f6/e3e3\x07";

    #[test]
    fn replies_in_every_form_are_understood() {
        let dark = Some(Background::Dark);
        let light = Some(Background::Light);
        for (reply, expected) in [
            ("\x1b]11;rgb:1e1e/1e1e/2e2e\x07", dark),
            ("\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\", dark),
            ("]11;rgb:ffff/ffff/ffff\x07", light),
            ("\x1b]11;rgb:f/f/f\x07", light),
            ("\x1b]11;rgb:00/2b/36\x1b\\", dark),
            ("\x1b]11;rgba:fdfd/f6f6/e3e3/ffff\x07", light),
            ("\x1b]11;rgb:ffff/ffff\x07", None),
            ("\x1b]11;rgb:fffff/0/0\x07", None),
            ("\x1b]11;white\x07", None),
            ("\x1b]11;\x07", None),
        ] {
            assert_eq!(parse_reply(reply.as_bytes()), expected, "{reply:?}");
        }
    }

    #[test]
    fn our_reply_sets_the_theme_and_is_consumed() {
        let (parser, handler) = (parser(), auto_handler());
        assert_eq!(sent(&parser), b"\x1b[?2031h\x1b]11;?\x07");

        let key = KeyEvent::BackgroundReport(LIGHT.to_vec());
        let forward = handle_report_using(&key, &parser, &handler, || {});
        assert_eq!(forward, Some(&b""[..]));
        let selected = gc_config::preset_values("light").unwrap().selected;
        assert_eq!(
            handler.lock().unwrap().theme().selected_on,
            gc_overlay::parse_style(&selected).unwrap()
        );
    }

    #[test]
    fn a_programs_reply_is_forwarded_untouched() {
        let (parser, handler) = (parser(), auto_handler());
        sent(&parser);
        parser.lock().unwrap().process_bytes(b"\x1b]11;?\x07");
        let key = KeyEvent::BackgroundReport(LIGHT.to_vec());
        let forwarded = || handle_report_using(&key, &parser, &handler, || {});
        assert_eq!(forwarded(), Some(&b""[..]));
        assert_eq!(forwarded(), Some(LIGHT));
        // Nobody is known to have asked: pass it on.
        assert_eq!(forwarded(), Some(LIGHT));
    }

    #[test]
    fn queries_do_not_pile_up_and_a_failed_one_can_be_repeated() {
        let parser = parser();
        assert!(!sent(&parser).is_empty());
        assert!(sent(&parser).is_empty());

        let parser = self::parser();
        query_using(&parser, |_| Err(std::io::Error::other("gone")));
        assert_eq!(awaiting_reply(&parser), None);
        assert_eq!(sent(&parser), BACKGROUND_QUERY);
    }

    #[test]
    fn a_scheme_report_asks_for_the_color_again() {
        let (parser, handler) = (parser(), auto_handler());
        sent(&parser);
        let report = b"\x1b[?997;2n".as_slice();
        let key = KeyEvent::ColorSchemeReport(report.to_vec());

        let mut asked = false;
        let forward = handle_report_using(&key, &parser, &handler, || asked = true);
        assert_eq!(forward, Some(&b""[..]));
        assert!(asked);

        // Reports stay on after the preset is changed, but do nothing.
        handler.lock().unwrap().set_auto_themes(None);
        let mut asked = false;
        let forward = handle_report_using(&key, &parser, &handler, || asked = true);
        assert_eq!(forward, Some(&b""[..]));
        assert!(!asked);

        // Without `auto`, the report is somebody else's.
        let forward = handle_report_using(&key, &self::parser(), &handler, || {});
        assert_eq!(forward, Some(report));
    }

    #[test]
    fn keys_are_not_reports() {
        assert_eq!(
            handle_report_using(&KeyEvent::Tab, &parser(), &auto_handler(), || {}),
            None
        );
    }
}
