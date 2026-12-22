//! Who asked the terminal about its colors.
//!
//! Replies to `OSC 11 ; ?` (background color) and color-scheme reports
//! (`CSI ? 997 ; Ps n`) arrive on stdin without saying whom they are for. As
//! with cursor position reports, the proxy has to keep the answers to its own
//! questions and pass on the ones a program behind it is waiting for.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::CprOwner;

/// How long a query may go unanswered before it stops holding its place in
/// the queue. Same reasoning and value as the proxy's CPR threshold.
const STALE_AFTER: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
pub struct ColorQueries {
    /// Pending `OSC 11 ; ?` queries in the order the terminal got them, which
    /// is the order it answers in.
    background: VecDeque<(CprOwner, Instant)>,
    /// The proxy turned color-scheme reports on (DECSET 2031).
    watching: bool,
    /// A program behind the proxy turned them on.
    program_watching: bool,
    /// A program asked whether 2031 is on. It hears "yes" because of the
    /// proxy and may rely on that without setting the mode itself (Neovim
    /// does), so it counts as watching until the next prompt.
    program_probed: bool,
    /// A program turned 2031 off, for the proxy as well.
    needs_rearm: bool,
    /// Unanswered one-shot `CSI ? 996 n` queries from programs.
    scheme_queries: u16,
}

/// Who a color-scheme report is for. Can be both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemeReportFor {
    pub proxy: bool,
    pub program: bool,
}

impl ColorQueries {
    /// Record that the proxy is about to query the background. Returns `false`
    /// if one of its queries is still in flight; its reply will do.
    pub fn begin_own_background_query(&mut self) -> bool {
        self.begin_own_background_query_at(Instant::now())
    }

    fn begin_own_background_query_at(&mut self, now: Instant) -> bool {
        self.background
            .retain(|(owner, at)| *owner == CprOwner::Shell || now - *at < STALE_AFTER);
        if self.background.iter().any(|(o, _)| *o == CprOwner::Ours) {
            return false;
        }
        self.background.push_back((CprOwner::Ours, now));
        true
    }

    /// Undo [`Self::begin_own_background_query`] after a failed write.
    pub fn cancel_own_background_query(&mut self) {
        self.background.retain(|(o, _)| *o == CprOwner::Shell);
    }

    pub(crate) fn program_queried_background(&mut self) {
        self.background.push_back((CprOwner::Shell, Instant::now()));
    }

    /// Time since the latest unanswered background query, `None` if there is
    /// none. The proxy's own query counts however old it is: consuming a very
    /// late reply beats typing it into the shell.
    pub fn awaiting_background(&mut self) -> Option<Duration> {
        self.awaiting_background_at(Instant::now())
    }

    fn awaiting_background_at(&mut self, now: Instant) -> Option<Duration> {
        self.drop_stale_program_queries(now);
        self.background.back().map(|(_, at)| now - *at)
    }

    /// Time since the proxy's own background query, if its reply may still
    /// come. For when output is no longer parsed, so that queries by programs
    /// go unseen: unlike above, an old query then says nothing about a reply.
    pub fn awaiting_own_background(&mut self) -> Option<Duration> {
        let now = Instant::now();
        self.background
            .retain(|(owner, at)| *owner == CprOwner::Ours && now - *at < STALE_AFTER);
        self.awaiting_background_at(now)
    }

    /// Whom the background reply that just arrived is for. `None` when nobody
    /// is known to have asked.
    pub fn claim_background_reply(&mut self) -> Option<CprOwner> {
        self.claim_background_reply_at(Instant::now())
    }

    fn claim_background_reply_at(&mut self, now: Instant) -> Option<CprOwner> {
        self.drop_stale_program_queries(now);
        // Terminals answer in order, so if our query has been waiting this
        // long and a program has asked since, the reply is the program's.
        if self.background.len() > 1 {
            self.background
                .retain(|(owner, at)| *owner == CprOwner::Shell || now - *at < STALE_AFTER);
        }
        self.background.pop_front().map(|(owner, _)| owner)
    }

    fn drop_stale_program_queries(&mut self, now: Instant) {
        self.background
            .retain(|(owner, at)| *owner == CprOwner::Ours || now - *at < STALE_AFTER);
    }

    /// Record that the proxy turns on color-scheme reports.
    pub fn watch_scheme(&mut self) {
        self.watching = true;
    }

    pub fn is_watching_scheme(&self) -> bool {
        self.watching
    }

    /// Whether the proxy has to turn color-scheme reports back on because a
    /// program turned them off. Clears the request.
    pub fn take_scheme_rearm(&mut self) -> bool {
        std::mem::take(&mut self.needs_rearm)
    }

    /// Whom the color-scheme report that just arrived is for.
    pub fn claim_scheme_report(&mut self) -> SchemeReportFor {
        let queried = self.scheme_queries > 0;
        self.scheme_queries = self.scheme_queries.saturating_sub(1);
        SchemeReportFor {
            proxy: self.watching,
            program: queried || self.program_watching || self.program_probed || !self.watching,
        }
    }

    pub(crate) fn program_set_scheme_reports(&mut self, on: bool) {
        self.program_watching = on;
        if !on {
            self.program_probed = false;
            self.needs_rearm = self.watching;
        }
    }

    pub(crate) fn program_probed_scheme_reports(&mut self) {
        self.program_probed = true;
    }

    pub(crate) fn program_queried_scheme(&mut self) {
        self.scheme_queries = self.scheme_queries.saturating_add(1);
    }

    /// The shell is at a prompt again, so a program that only probed is gone.
    pub(crate) fn prompt_started(&mut self) {
        self.program_probed = false;
        self.scheme_queries = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TerminalParser;

    fn parser() -> TerminalParser {
        TerminalParser::new(24, 80)
    }

    fn feed(p: &mut TerminalParser, bytes: &[u8]) {
        p.process_bytes(bytes);
    }

    #[test]
    fn replies_go_to_whoever_asked_in_order() {
        let mut p = parser();
        assert!(p.state_mut().colors_mut().begin_own_background_query());
        feed(&mut p, b"\x1b]11;?\x07");
        feed(&mut p, b"\x1b]11;?\x1b\\");
        let c = p.state_mut().colors_mut();
        assert_eq!(c.claim_background_reply(), Some(CprOwner::Ours));
        assert_eq!(c.claim_background_reply(), Some(CprOwner::Shell));
        assert_eq!(c.claim_background_reply(), Some(CprOwner::Shell));
        assert_eq!(c.claim_background_reply(), None);
        assert_eq!(c.awaiting_background(), None);
    }

    #[test]
    fn only_background_queries_are_counted() {
        let mut p = parser();
        // Setting the color, asking for the foreground or the cursor color.
        feed(&mut p, b"\x1b]11;#ffffff\x07\x1b]10;?\x07\x1b]12;?\x07");
        assert_eq!(p.state_mut().colors_mut().awaiting_background(), None);
        // `OSC 10 ; ? ; ?` asks for colors 10 and 11 in one go.
        feed(&mut p, b"\x1b]10;?;?\x07");
        let c = p.state_mut().colors_mut();
        assert_eq!(c.claim_background_reply(), Some(CprOwner::Shell));
        assert_eq!(c.claim_background_reply(), None);
    }

    #[test]
    fn a_second_own_query_waits_for_the_first() {
        let mut c = ColorQueries::default();
        let t0 = Instant::now();
        assert!(c.begin_own_background_query_at(t0));
        assert!(!c.begin_own_background_query_at(t0 + Duration::from_secs(1)));
        // The first one was never answered: try again.
        assert!(c.begin_own_background_query_at(t0 + Duration::from_secs(31)));
        assert_eq!(c.background.len(), 1);
    }

    #[test]
    fn a_very_late_reply_is_still_ours() {
        let mut c = ColorQueries::default();
        let t0 = Instant::now();
        c.begin_own_background_query_at(t0);
        let late = t0 + Duration::from_secs(300);
        assert_eq!(
            c.awaiting_background_at(late),
            Some(Duration::from_secs(300))
        );
        assert_eq!(c.claim_background_reply_at(late), Some(CprOwner::Ours));
    }

    #[test]
    fn an_unanswered_own_query_does_not_steal_a_programs_reply() {
        let mut c = ColorQueries::default();
        let t0 = Instant::now();
        c.begin_own_background_query_at(t0);
        let later = t0 + Duration::from_secs(60);
        c.background.push_back((CprOwner::Shell, later));
        assert_eq!(c.claim_background_reply_at(later), Some(CprOwner::Shell));
        assert_eq!(c.claim_background_reply_at(later), None);
    }

    #[test]
    fn scheme_reports_reach_programs_that_want_them() {
        let only_proxy = SchemeReportFor {
            proxy: true,
            program: false,
        };
        let both = SchemeReportFor {
            proxy: true,
            program: true,
        };
        let mut p = parser();
        // Not watching: whoever turned reports on is behind the proxy.
        assert_eq!(
            p.state_mut().colors_mut().claim_scheme_report(),
            SchemeReportFor {
                proxy: false,
                program: true
            }
        );

        p.state_mut().colors_mut().watch_scheme();
        assert_eq!(p.state_mut().colors_mut().claim_scheme_report(), only_proxy);

        feed(&mut p, b"\x1b[?2031h");
        assert_eq!(p.state_mut().colors_mut().claim_scheme_report(), both);
        assert!(!p.state_mut().colors_mut().take_scheme_rearm());

        feed(&mut p, b"\x1b[?2031l");
        assert!(p.state_mut().colors_mut().take_scheme_rearm());
        assert!(!p.state_mut().colors_mut().take_scheme_rearm());
        assert_eq!(p.state_mut().colors_mut().claim_scheme_report(), only_proxy);

        // One-shot query.
        feed(&mut p, b"\x1b[?996n");
        assert_eq!(p.state_mut().colors_mut().claim_scheme_report(), both);
        assert_eq!(p.state_mut().colors_mut().claim_scheme_report(), only_proxy);

        // Probed only, until the program is gone.
        feed(&mut p, b"\x1b[?2031$p");
        assert_eq!(p.state_mut().colors_mut().claim_scheme_report(), both);
        feed(&mut p, b"\x1b]133;A\x07");
        assert_eq!(p.state_mut().colors_mut().claim_scheme_report(), only_proxy);
    }

    #[test]
    fn a_terminal_reset_needs_a_rearm_only_when_watching() {
        let mut p = parser();
        feed(&mut p, b"\x1bc");
        assert!(!p.state_mut().colors_mut().take_scheme_rearm());
        p.state_mut().colors_mut().watch_scheme();
        feed(&mut p, b"\x1bc");
        assert!(p.state_mut().colors_mut().take_scheme_rearm());
    }
}
