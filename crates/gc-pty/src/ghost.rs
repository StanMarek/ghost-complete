//! State of the ghost text: the rest of the line, shown after the cursor.

use gc_config::GhostTextMode;
use gc_parser::TerminalState;

use crate::crash::Area;

#[derive(Default)]
pub(crate) struct GhostText {
    pub(crate) mode: GhostTextMode,
    /// What it continues: the line and the rest of it, the latter in full
    /// even where only a part fits on the screen.
    pub(crate) offer: Option<(String, String)>,
    /// What is on the screen, unless that isn't certain.
    pub(crate) drawn: Option<String>,
    /// Where the cursor was then, and how many cells need erasing.
    pub(crate) area: Option<Area>,
    /// The shell got a key and has not reported the line since.
    pub(crate) awaits_report: bool,
    /// The user opened the popup in mode `only`: it stays open while typing.
    pub(crate) popup_wanted: bool,
    /// The only thing that the last word can become, by line.
    pub(crate) only_match: Option<(String, String)>,
    /// The last answer of the history, by line.
    pub(crate) from_history: Option<(String, Option<String>)>,
}

impl GhostText {
    pub(crate) fn is_idle(&self) -> bool {
        self.mode == GhostTextMode::Off && self.area.is_none()
    }

    pub(crate) fn width(&self) -> u16 {
        self.area.map_or(0, |area| area.width)
    }

    /// The offered text, if it still continues the line in `state`.
    pub(crate) fn acceptable(&self, state: &TerminalState) -> Option<&str> {
        let (line, rest) = self.offer.as_ref()?;
        let is_current = !self.awaits_report && typed_line(state) == Some(line);
        is_current.then_some(rest.as_str())
    }
}

/// The line, if the cursor is at the end of it and there is only one.
///
/// Only the shell counts: output that looks like its report could otherwise
/// have the user send a command from the history to the program that runs.
pub(crate) fn typed_line(state: &TerminalState) -> Option<&str> {
    let line = state
        .command_buffer()
        .filter(|_| state.is_buffer_signed())?;
    let is_at_end = state.buffer_cursor() == line.chars().count();
    (is_at_end && !line.is_empty() && !line.contains(char::is_control)).then_some(line)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use gc_config::GhostTextMode;
    use gc_parser::TerminalParser;
    use gc_suggest::commands::CommandsProvider;
    use gc_suggest::history::HistoryProvider;
    use gc_suggest::specs::SpecStore;
    use gc_suggest::{Suggestion, SuggestionEngine, SuggestionKind};

    use crate::handler::InputHandler;
    use crate::input::KeyEvent;

    const HISTORY: [&str; 2] = ["git status --short", "cargo test"];

    /// The proxy without its tasks.
    struct Session {
        handler: InputHandler,
        parser: Arc<Mutex<TerminalParser>>,
    }

    impl Session {
        fn new(mode: GhostTextMode) -> Self {
            let specs = concat!(env!("CARGO_MANIFEST_DIR"), "/../../specs");
            let engine = SuggestionEngine::with_providers(
                SpecStore::load_from_dir(specs.as_ref()).unwrap().store,
                HistoryProvider::from_entries(HISTORY.map(String::from).to_vec()),
                CommandsProvider::from_list(Vec::new()),
            );
            let mut handler = InputHandler::new(&[], gc_terminal::TerminalProfile::for_ghostty())
                .unwrap()
                .test_with_engine(engine);
            handler.set_ghost_text(mode);
            let mut session = Self {
                handler,
                parser: Arc::new(Mutex::new(TerminalParser::new(10, 40))),
            };
            let mut parser = session.parser.lock().unwrap();
            parser.state_mut().accept_reports("secret".into());
            drop(parser);
            session.shell("\r\x1b[J$ ");
            session
        }

        /// The shell prints `output`. Returns what the terminal got.
        fn shell(&mut self, output: &str) -> String {
            let mut parser = self.parser.lock().unwrap();
            parser.process_bytes(output.as_bytes());
            let dirty = parser.state_mut().take_display_dirty();
            let scrolls = parser.state_mut().take_viewport_scroll_count();
            let reported = parser.state_mut().take_buffer_dirty();
            let is_whole = parser.state().is_between_sequences();
            drop(parser);
            let mut out = Vec::new();
            self.handler
                .handle_terminal_output(&mut out, dirty, scrolls);
            if !is_whole {
                self.handler.unfinished_output(&mut out);
            }
            out.extend_from_slice(output.as_bytes());
            if reported {
                self.handler.line_reported();
            }
            self.handler.output_written(&self.parser, &mut out);
            String::from_utf8(out).unwrap()
        }

        /// The shell shows `added` at the end of `line`.
        fn type_into(&mut self, line: &str, added: &str) -> String {
            let end = line.chars().count();
            self.shell(&format!("\x1b]7772;{end};{line};secret\x07{added}"))
        }

        fn press(&mut self, key: KeyEvent) -> (String, String) {
            let mut out = Vec::new();
            let forward = self.handler.process_key(&key, &self.parser, &mut out);
            let text = |bytes| String::from_utf8(bytes).unwrap();
            (text(forward), text(out))
        }
    }

    fn drawn(text: &str) -> String {
        format!("\x1b[?2026h\x1b7\x1b[0m\x1b[2m{text}\x1b[0m\x1b8\x1b[?2026l")
    }

    #[test]
    fn follows_the_line_and_is_erased_before_any_output() {
        let mut s = Session::new(GhostTextMode::WithPopup);
        let out = s.type_into("git%20s", "git s");
        assert!(out.ends_with(&drawn("tatus --short")), "{out:?}");

        // First the old text goes, then the shell's output comes.
        let out = s.type_into("git%20st", "t");
        let erased = "\x1b7\x1b[0m\x1b[13X\x1b8";
        assert!(out.starts_with(&format!("{erased}\x1b]7772")), "{out:?}");
        assert!(out.ends_with(&drawn("atus --short")), "{out:?}");

        // Enter: the line stays the same, the cursor leaves it.
        assert_eq!(s.press(KeyEvent::Enter).0, "\r");
        let out = s.shell("\r\r\n");
        assert_eq!(out, "\x1b7\x1b[0m\x1b[12X\x1b8\r\r\n");
        assert_eq!(
            s.shell("\x1b]7771;C\x07M a.rs\r\n"),
            "\x1b]7771;C\x07M a.rs\r\n"
        );
    }

    #[test]
    fn only_at_the_end_of_a_line() {
        let mut s = Session::new(GhostTextMode::WithPopup);
        let has_text = |out: String| out.contains("\x1b[2m");
        assert!(has_text(s.type_into("git%20s", "git s")));
        assert!(!has_text(s.shell("\x1b]7772;4;git%20s;secret\x07\x08")));
        assert!(!has_text(s.type_into("git%20s%0a", "\r\n")));
        assert!(!has_text(s.type_into("nothing", "nothing")));
        let mut off = Session::new(GhostTextMode::Off);
        assert!(!has_text(off.type_into("git%20s", "git s")));
    }

    #[test]
    fn output_cannot_ask_for_a_command_from_the_history() {
        let mut s = Session::new(GhostTextMode::WithPopup);
        for forged in ["7772;5;git%20s", "7772;5;git%20s;guess", "7770;5;git s"] {
            let out = s.shell(&format!("\x1b]7771;A\x07\x1b]{forged}\x07git s"));
            assert!(!out.contains("\x1b[2m"), "{out:?}");
            assert_eq!(s.press(KeyEvent::ArrowRight).0, "\x1b[C");
        }
        // Nor does it take over a line that the shell did report.
        s.type_into("git%20s", "\r\x1b[J$ git s");
        s.shell("\x1b]7772;5;cargo\x07");
        assert_eq!(s.press(KeyEvent::ArrowRight).0, "\x1b[C");
    }

    #[test]
    fn stays_out_of_what_the_shell_has_not_finished() {
        let mut s = Session::new(GhostTextMode::WithPopup);
        let text = "\x1b[2mtatus";
        assert!(s.type_into("git%20s", "git s").contains(text));
        // Erased before the sequence starts, not when it has an effect.
        let out = s.shell("\x1b[3");
        assert!(out.ends_with("\x1b[13X\x1b8\x1b[3"), "{out:?}");
        assert!(s.shell("1m\x1b[m").contains(text));
        assert!(!s.shell("\x1b7\r").contains(text));
        assert!(s.shell("\x1b8").contains(text));
    }

    #[test]
    fn waits_until_the_screen_shows_what_was_parsed() {
        let mut s = Session::new(GhostTextMode::WithPopup);
        let typed = b"\x1b]7772;5;git%20s;secret\x07git s";
        s.parser.lock().unwrap().process_bytes(typed);
        let mut out = Vec::new();
        s.handler.update_ghost_text(&s.parser, &mut out);
        assert!(out.is_empty());
        s.handler.output_written(&s.parser, &mut out);
        assert!(!out.is_empty());
    }

    #[test]
    fn a_resize_leaves_nothing_behind_when_output_overtakes_it() {
        let mut s = Session::new(GhostTextMode::WithPopup);
        s.type_into("git%20s", "git s");
        // Not written, as the output came first.
        s.handler.handle_resize(&s.parser, &mut Vec::new());
        assert!(s.shell("\r").starts_with("\x1b7\x1b[0m\x1b[13X\x1b8\r"));
    }

    #[test]
    fn accepts_only_what_was_written() {
        let mut s = Session::new(GhostTextMode::WithPopup);
        s.type_into("git%20s", "git s");
        let ticket = s.handler.overlay_write_ticket();
        s.handler
            .discard_overlay_ownership_after_stale_write(ticket);
        assert_eq!(s.press(KeyEvent::ArrowRight).0, "\x1b[C");
    }

    #[test]
    fn stays_left_of_a_right_prompt() {
        let mut s = Session::new(GhostTextMode::WithPopup);
        s.shell("\x1b[8C main\r\x1b[2C");
        let out = s.type_into("git%20s", "git s");
        assert!(out.ends_with(&drawn("ta…")), "{out:?}");
        // All of it is inserted nevertheless.
        assert_eq!(s.press(KeyEvent::ArrowRight).0, "tatus --short");
    }

    #[test]
    fn right_arrow_accepts_once() {
        let mut s = Session::new(GhostTextMode::WithPopup);
        assert_eq!(s.press(KeyEvent::ArrowRight).0, "\x1b[C");
        s.type_into("git%20s", "git s");
        assert_eq!(s.press(KeyEvent::ArrowRight).0, "tatus --short");
        // The shell hasn't shown it yet.
        assert_eq!(s.press(KeyEvent::ArrowRight).0, "\x1b[C");
        s.type_into("git%20st", "t");
        assert_eq!(s.press(KeyEvent::Printable('x')).0, "x");
        assert_eq!(s.press(KeyEvent::ArrowRight).0, "\x1b[C");
    }

    #[test]
    fn accepts_a_word() {
        let config = gc_config::KeybindingsConfig {
            accept_word: "ctrl+f".into(),
            ..Default::default()
        };
        let keys = crate::handler::Keybindings::from_config(&config).unwrap();
        let mut s = Session::new(GhostTextMode::WithPopup);
        s.handler = s.handler.with_keybindings(keys);
        s.type_into("git", "git");
        assert_eq!(s.press(KeyEvent::Ctrl('f')).0, " status");
        s.type_into("git%20status", " status");
        assert_eq!(s.press(KeyEvent::Ctrl('f')).0, " --short");
    }

    #[test]
    fn follows_the_selected_suggestion() {
        let mut s = Session::new(GhostTextMode::WithPopup);
        s.type_into("git%20s", "git s");
        let suggestion = |text: &str| Suggestion {
            text: text.into(),
            kind: SuggestionKind::Subcommand,
            ..Default::default()
        };
        let suggestions = vec![suggestion("stash"), suggestion("bisect")];
        s.handler = s.handler.test_with_visible_suggestions(suggestions, 1);
        let (_, out) = s.press(KeyEvent::ArrowUp);
        assert!(out.contains("\x1b[2mtash\x1b[0m\x1b[9X"), "{out:?}");
        // A fuzzy match doesn't continue the word.
        let (_, out) = s.press(KeyEvent::ArrowDown);
        assert!(out.contains("\x1b7\x1b[0m\x1b[13X\x1b8"), "{out:?}");
        s.press(KeyEvent::ArrowUp);
        // Like Tab, with a space.
        let (inserted, _) = s.press(KeyEvent::ArrowRight);
        assert!(inserted.ends_with("stash "), "{inserted:?}");
    }

    #[tokio::test]
    async fn without_a_popup_it_offers_the_only_match() {
        let mut s = Session::new(GhostTextMode::Only);
        s.type_into("git%20cherry-", "git cherry-");
        let mut out = Vec::new();
        s.handler.trigger(&s.parser, &mut out);
        assert!(out.is_empty(), "no popup");
        s.handler.update_ghost_text(&s.parser, &mut out);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("\x1b[2mpick\x1b[0m"));
        assert_eq!(s.press(KeyEvent::ArrowRight).0, "pick");

        // The trigger key opens it.
        s.type_into("git%20c", "\x1b[K");
        let (_, out) = s.press(KeyEvent::CtrlSlash);
        assert!(out.contains("Switch branches"), "{out:?}");
    }
}
