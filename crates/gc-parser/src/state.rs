use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::boundary::Boundary;
use crate::row::Row;
use crate::ColorQueries;

/// Origin of a pending terminal query, in the first place a CPR (Cursor
/// Position Report) request; [`ColorQueries`] shares it. Used by the
/// proxy to decide whether an incoming `CSI row;col R` response should be
/// consumed for ghost-complete's own cursor sync (`Ours`) or forwarded to
/// the program inside the PTY that asked for it (`Shell`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CprOwner {
    Ours,
    Shell,
}

/// Opaque handle returned by [`TerminalState::enqueue_cpr`]. Pass it to
/// [`TerminalState::rollback_cpr`] when a `CSI 6n` write fails partway so
/// the queued entry is removed without corrupting dispatch alignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CprToken(u64);

/// Structured shell-side runtime diagnostic carried by OSC 7774.
///
/// The reason-code set is documented in ADR 0007. `Unknown` exists so a
/// stale parser observing a new reason code from a newer shell integration
/// does not silently drop the frame — downstream consumers can still log
/// the raw code and detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Diagnostic {
    EnvTruncated { bytes_emitted: u64 },
    ZleHookDisabled { widget_descriptor: String },
    Unknown { code: String, detail: String },
}

/// Operator-friendly colon-separated rendering, matched against the trace
/// shape promised by ADR 0007 (`<reason_code>:<detail>`). Used by the
/// `tracing::warn!` emission in `performer.rs` so the operator sees
/// `shell-side runtime diagnostic: env_truncated:65536` rather than the
/// derived `Debug` output.
impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Diagnostic::EnvTruncated { bytes_emitted } => {
                write!(f, "env_truncated:{bytes_emitted}")
            }
            Diagnostic::ZleHookDisabled { widget_descriptor } => {
                write!(f, "zle_hook_disabled:{widget_descriptor}")
            }
            Diagnostic::Unknown { code, detail } => {
                if detail.is_empty() {
                    write!(f, "{code}")
                } else {
                    write!(f, "{code}:{detail}")
                }
            }
        }
    }
}

#[derive(Debug)]
struct CprEntry {
    owner: CprOwner,
    id: u64,
    enqueued_at: Instant,
    /// Where we thought the cursor was.
    requested_at: Position,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Position {
    row: u16,
    col: u16,
    /// Rows scrolled so far.
    scrolled: u64,
    /// How often the cursor was sent to a row by its number so far.
    row_set: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CursorSnapshot {
    row: u16,
    col: u16,
    screen_cols: u16,
    pending_wrap: bool,
    autowrap: bool,
}

/// Tracks terminal state derived from the VT escape sequence stream.
///
/// Maintains cursor position, screen dimensions, prompt boundaries (OSC 133),
/// and current working directory (OSC 7). Updated by the `vte::Perform`
/// implementation in `performer.rs`.
#[derive(Debug)]
pub struct TerminalState {
    cursor_row: u16,
    cursor_col: u16,
    screen_rows: u16,
    screen_cols: u16,
    saved_cursor: Option<CursorSnapshot>,
    prompt_row: Option<u16>,
    autowrap: bool,
    pending_wrap: bool,
    /// The row the cursor is in.
    row: Row,
    display_dirty: bool,
    viewport_scroll_count: u16,
    cwd: Option<PathBuf>,
    /// Host authority of the OSC 7 report that set `cwd` (empty for
    /// `file:///path`). Lets the proxy tell local reports from remote ones.
    cwd_host: Option<String>,
    shell_env: Option<HashMap<String, String>>,
    in_prompt: bool,
    command_buffer: Option<String>,
    buffer_cursor: usize,
    buffer_dirty: bool,
    /// True iff the most recent buffer event has not yet been followed by ANY
    /// display-changing op. Best-effort proxy for "shell ZLE redraw has applied" —
    /// the proxy treats the next display op as evidence the redraw landed, so
    /// the popup is anchored to fresh cursor geometry.
    /// Set sites: `set_command_buffer`. Clear sites: `clear_command_buffer`,
    /// `mark_display_dirty`.
    buffer_pending_display: bool,
    cwd_dirty: bool,
    shell_env_dirty: bool,
    cursor_sync_requested: bool,
    cpr_synced: bool,
    /// One-shot guard so the deprecation warning for the legacy OSC 7770
    /// raw-framing path fires at most once per `TerminalState` instance.
    /// Subsequent legacy dispatches downgrade to a `trace!` line so a stale
    /// shell does not spam the proxy log on every keystroke. Production
    /// currently constructs a single parser per proxy session, so this is
    /// effectively per-process. See ADR 0003.
    legacy_osc7770_warned: bool,
    /// Last OSC 7774 diagnostic frame; consumers drain via
    /// [`Self::take_diagnostic`]. Currently observation-only (parser tests
    /// and the `tracing::warn!` emitted inline by `osc_dispatch`); reserved
    /// for future proxy consumers. Overwritten by each new diagnostic until
    /// drained.
    last_diagnostic: Option<Diagnostic>,
    /// FIFO queue of pending CPR requests in send-order.
    ///
    /// Terminals respond to `CSI 6n` requests in the same order they
    /// receive them. The queue head is therefore the owner of the next
    /// `CSI row;col R` response that will arrive on stdin. Task B pushes
    /// when it sends or observes a request; Task A pops the head when a
    /// response arrives. See `gc-pty/src/proxy.rs` for the call sites.
    cpr_queue: VecDeque<CprEntry>,
    /// Monotonic counter assigning unique IDs to CPR queue entries so
    /// `rollback_cpr` can locate and remove an entry even after Task A has
    /// popped earlier siblings.
    next_cpr_id: u64,
    /// Of the request that was answered last.
    cpr_requested_at: Option<Position>,
    /// See [`Position`].
    scrolled: u64,
    row_set: u64,
    colors: ColorQueries,
    /// Secret that OSC 7773 and 7775 frames must carry. `None` ignores them
    /// all.
    report_nonce: Option<String>,
    is_buffer_signed: bool,
    boundary: Boundary,
    /// The shell has saved the cursor and not restored it yet.
    is_cursor_saved: bool,
    /// See [`Self::output_written`].
    is_screen_behind: bool,
    /// Everything below the cursor's row is blank.
    is_blank_below: bool,
    has_background: bool,
    /// Reverse video. Like a background color, it makes spaces visible.
    is_reversed: bool,
    command_events: Vec<CommandEvent>,
}

/// What the shell reports about a command it runs (OSC 7775, see ADR 0010).
#[derive(Clone, PartialEq, Eq)]
pub enum CommandEvent {
    Started {
        line: String,
        /// The shell's directory at that moment.
        cwd: Option<PathBuf>,
    },
    Finished {
        status: i32,
    },
}

/// Without the command line, which must not end up in a log.
impl fmt::Debug for CommandEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Started { line, .. } => write!(f, "Started({} bytes)", line.len()),
            Self::Finished { status } => write!(f, "Finished({status})"),
        }
    }
}

impl TerminalState {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            cursor_row: 0,
            cursor_col: 0,
            screen_rows: rows.max(1),
            screen_cols: cols.max(1),
            saved_cursor: None,
            prompt_row: None,
            autowrap: true,
            pending_wrap: false,
            row: Row::blank(cols.max(1)),
            display_dirty: false,
            viewport_scroll_count: 0,
            cwd: None,
            cwd_host: None,
            shell_env: None,
            in_prompt: false,
            command_buffer: None,
            buffer_cursor: 0,
            buffer_dirty: false,
            buffer_pending_display: false,
            cwd_dirty: false,
            shell_env_dirty: false,
            cursor_sync_requested: false,
            cpr_synced: false,
            legacy_osc7770_warned: false,
            last_diagnostic: None,
            cpr_queue: VecDeque::new(),
            next_cpr_id: 0,
            cpr_requested_at: None,
            scrolled: 0,
            row_set: 0,
            colors: ColorQueries::default(),
            report_nonce: None,
            is_buffer_signed: false,
            boundary: Boundary::default(),
            is_cursor_saved: false,
            is_screen_behind: false,
            is_blank_below: false,
            has_background: false,
            is_reversed: false,
            command_events: Vec::new(),
        }
    }

    /// Accept OSC 7773 and 7775 frames that carry `nonce`, and trust 7772
    /// ones that do.
    pub fn accept_reports(&mut self, nonce: String) {
        self.report_nonce = Some(nonce);
    }

    pub(crate) fn is_report_nonce(&self, nonce: &[u8]) -> bool {
        self.report_nonce
            .as_ref()
            .is_some_and(|expected| expected.as_bytes() == nonce)
    }

    /// Whether the command buffer is certainly from the shell, not from output
    /// that looks like its report.
    pub fn is_buffer_signed(&self) -> bool {
        self.is_buffer_signed
    }

    pub(crate) fn push_command_event(&mut self, event: CommandEvent) {
        self.command_events.push(event);
    }

    /// Drains the commands reported since the last call, oldest first.
    pub fn take_command_events(&mut self) -> Vec<CommandEvent> {
        std::mem::take(&mut self.command_events)
    }

    /// Returns true the first time it is called per `TerminalState`,
    /// false thereafter. Used by the OSC 7770 (legacy) dispatch to log a
    /// one-shot deprecation warning while downgrading repeated hits to
    /// `trace!` to avoid spamming the log when a stale shell is talking
    /// to a new binary. Idempotent after first call. See ADR 0003.
    pub(crate) fn check_and_set_legacy_osc7770_warned(&mut self) -> bool {
        if self.legacy_osc7770_warned {
            false
        } else {
            self.legacy_osc7770_warned = true;
            true
        }
    }

    pub fn update_dimensions(&mut self, rows: u16, cols: u16) {
        self.screen_rows = rows.max(1);
        if self.screen_cols != cols.max(1) {
            self.screen_cols = cols.max(1);
            self.enter_unknown_rows();
        }
        self.pending_wrap = false;
        self.clamp_cursor();
    }

    pub fn cursor_position(&self) -> (u16, u16) {
        (self.cursor_row, self.cursor_col)
    }

    pub fn screen_dimensions(&self) -> (u16, u16) {
        (self.screen_rows, self.screen_cols)
    }

    pub fn prompt_row(&self) -> Option<u16> {
        self.prompt_row
    }

    pub fn viewport_scroll_count(&self) -> u16 {
        self.viewport_scroll_count
    }

    pub fn cwd(&self) -> Option<&PathBuf> {
        self.cwd.as_ref()
    }

    /// Host from the OSC 7 report that set [`Self::cwd`], verbatim — empty
    /// for `file:///path`. `None` until the first report arrives.
    pub fn cwd_host(&self) -> Option<&str> {
        self.cwd_host.as_deref()
    }

    pub fn shell_env(&self) -> Option<&HashMap<String, String>> {
        self.shell_env.as_ref()
    }

    pub fn in_prompt(&self) -> bool {
        self.in_prompt
    }

    pub fn command_buffer(&self) -> Option<&str> {
        self.command_buffer.as_deref()
    }

    pub fn buffer_cursor(&self) -> usize {
        self.buffer_cursor
    }

    /// Returns true if the command buffer was updated since the last check,
    /// and clears the flag atomically.
    pub fn take_buffer_dirty(&mut self) -> bool {
        let dirty = self.buffer_dirty;
        self.buffer_dirty = false;
        dirty
    }

    /// True while a buffer report is awaiting a display-changing byte. Callers
    /// (notably the proxy's trigger gate) should suppress popup placement on
    /// `true` to avoid anchoring to stale cursor geometry.
    pub fn buffer_pending_display(&self) -> bool {
        self.buffer_pending_display
    }

    /// Returns true if the CWD changed since the last check,
    /// and clears the flag atomically.
    pub fn take_cwd_dirty(&mut self) -> bool {
        let dirty = self.cwd_dirty;
        self.cwd_dirty = false;
        dirty
    }

    /// Returns true if the shell-reported environment changed since the
    /// last check, and clears the flag atomically.
    pub fn take_shell_env_dirty(&mut self) -> bool {
        let dirty = self.shell_env_dirty;
        self.shell_env_dirty = false;
        dirty
    }

    pub fn take_display_dirty(&mut self) -> bool {
        let dirty = self.display_dirty;
        self.display_dirty = false;
        dirty
    }

    /// Drains and returns the most recent OSC 7774 diagnostic, if any.
    /// One-shot per ADR 0007 — repeated polls without an intervening
    /// dispatch yield `None`.
    pub fn take_diagnostic(&mut self) -> Option<Diagnostic> {
        self.last_diagnostic.take()
    }

    pub(crate) fn record_diagnostic(&mut self, diagnostic: Diagnostic) {
        self.last_diagnostic = Some(diagnostic);
    }

    pub fn take_viewport_scroll_count(&mut self) -> u16 {
        let count = self.viewport_scroll_count;
        self.viewport_scroll_count = 0;
        count
    }

    /// Returns true if a CPR (Cursor Position Report) sync was requested
    /// since the last check, and clears the flag atomically.
    pub fn take_cursor_sync_requested(&mut self) -> bool {
        let requested = self.cursor_sync_requested;
        self.cursor_sync_requested = false;
        requested
    }

    /// Request a CPR-based cursor sync on the next opportunity.
    pub(crate) fn request_cursor_sync(&mut self) {
        self.cursor_sync_requested = true;
    }

    /// Validate that CPR coordinates (1-indexed) fall within screen bounds.
    /// Returns `false` for zero or out-of-range values, which indicate an
    /// injected or corrupted CPR response that should be discarded.
    pub fn validate_cpr_coordinates(&self, row_1: u16, col_1: u16) -> bool {
        row_1 > 0 && col_1 > 0 && row_1 <= self.screen_rows && col_1 <= self.screen_cols
    }

    /// Sync cursor position from a CPR response (1-indexed row/col from
    /// the terminal, converted to 0-indexed internally).
    ///
    /// The report says where the cursor was when we asked. Usually the shell
    /// has drawn some of its prompt since, so apply only the difference to
    /// where we thought it was.
    pub fn set_cursor_from_report(&mut self, row_1: u16, col_1: u16) {
        self.cpr_synced = true;
        let (row, col) = (row_1.saturating_sub(1), col_1.saturating_sub(1));
        let now = self.position();
        let then = self.cpr_requested_at.take().unwrap_or(now);
        if now == then {
            self.cursor_row = row;
            self.cursor_col = col;
            self.pending_wrap = false;
            self.clamp_cursor();
        } else if now.row_set == then.row_set {
            let scrolled = (now.scrolled - then.scrolled) as i64;
            let moved = i64::from(now.row) - i64::from(then.row) + scrolled;
            let last = i64::from(self.screen_rows) - 1;
            self.cursor_row = (i64::from(row) + moved).clamp(0, last) as u16;
            // The column is right: a prompt starts with a carriage return.
        }
    }

    fn position(&self) -> Position {
        Position {
            row: self.cursor_row,
            col: self.cursor_col,
            scrolled: self.scrolled,
            row_set: self.row_set,
        }
    }

    /// Returns true if a CPR sync completed since the last check,
    /// and clears the flag atomically. Used by the handler to know
    /// when the parser's cursor position has been corrected to match
    /// the real terminal, making any accumulated scroll deficit stale.
    pub fn take_cpr_synced(&mut self) -> bool {
        let synced = self.cpr_synced;
        self.cpr_synced = false;
        synced
    }

    /// Push a CPR request onto the back of the queue. Returns a token
    /// usable by [`Self::rollback_cpr`] if the corresponding `CSI 6n`
    /// write later fails.
    pub fn enqueue_cpr(&mut self, owner: CprOwner) -> CprToken {
        let id = self.next_cpr_id;
        self.next_cpr_id = self.next_cpr_id.wrapping_add(1);
        self.cpr_queue.push_back(CprEntry {
            owner,
            id,
            enqueued_at: Instant::now(),
            requested_at: self.position(),
        });
        CprToken(id)
    }

    /// Pop the oldest pending CPR entry. The owner identifies whether the
    /// matching response should be consumed locally (`Ours`) or forwarded
    /// to the PTY (`Shell`). Returns `None` if no request is outstanding —
    /// caller should log defensively and forward to the PTY in that case.
    pub fn claim_next_cpr(&mut self) -> Option<CprOwner> {
        let entry = self.cpr_queue.pop_front()?;
        self.cpr_requested_at = Some(entry.requested_at);
        Some(entry.owner)
    }

    /// Remove the entry identified by `token` if it is still pending.
    /// Returns `true` if the entry was removed, `false` if it was already
    /// claimed by [`Self::claim_next_cpr`] before rollback could run
    /// (i.e., the response arrived after the write-failure was triggered
    /// but before Task B reached this code path).
    ///
    /// Used by Task B to undo a queued `Ours` entry when the corresponding
    /// `CSI 6n` write fails — without rollback, the orphan would shift
    /// dispatch alignment for every subsequent CPR until pruned.
    pub fn rollback_cpr(&mut self, token: CprToken) -> bool {
        // Queue depth is bounded 0–2 in practice (one Ours + one Shell
        // in flight at most). VecDeque::remove is O(n) on the slice,
        // but n is negligible here and rollback is off the hot path —
        // it fires only on stdout write/flush failure.
        if let Some(pos) = self.cpr_queue.iter().position(|e| e.id == token.0) {
            self.cpr_queue.remove(pos);
            true
        } else {
            false
        }
    }

    /// Drop CPR entries whose age exceeds `max_age`. A misbehaving terminal
    /// can fail to respond to a `CSI 6n`, leaving orphans in the queue
    /// forever. This is the leak guard — call once per Task B iteration
    /// with a generous timeout (e.g. 30s, well past z4h's 5s `read -srt 5`
    /// deadline). Returns the number of entries dropped so the caller can
    /// emit a `tracing::warn!`.
    pub fn prune_stale_cpr(&mut self, max_age: Duration) -> usize {
        let now = Instant::now();
        let before = self.cpr_queue.len();
        self.cpr_queue
            .retain(|e| now.duration_since(e.enqueued_at) < max_age);
        before - self.cpr_queue.len()
    }

    /// Whether a response to one of our own CPR requests is still due.
    pub fn awaits_own_cpr(&self) -> bool {
        self.cpr_queue.iter().any(|e| e.owner == CprOwner::Ours)
    }

    /// Number of outstanding CPR requests across both owners. Diagnostics
    /// and tests only — no dispatch logic should branch on this.
    pub fn cpr_queue_len(&self) -> usize {
        self.cpr_queue.len()
    }

    /// Pending color queries and color-scheme reports; see [`ColorQueries`].
    pub fn colors_mut(&mut self) -> &mut ColorQueries {
        &mut self.colors
    }

    /// Override the command buffer with a predicted value (e.g., after Tab
    /// acceptance in directory chaining). Does NOT set `buffer_dirty` since
    /// this is a local prediction, not a shell-reported update via OSC 7770.
    pub fn predict_command_buffer(&mut self, buffer: String, cursor: usize) {
        self.buffer_cursor = cursor.min(buffer.chars().count());
        self.command_buffer = Some(buffer);
    }

    /// Blank cells from the cursor to the right, up to a right prompt or the
    /// edge. 0 when what is there isn't known.
    pub fn free_cells_after_cursor(&self) -> u16 {
        if self.pending_wrap {
            return 0;
        }
        self.row.free_from(self.cursor_col)
    }

    // -- mutation helpers used by Perform impl --

    /// The cursor moved to another row, which may have anything on it.
    fn moved_to_row(&mut self, before: u16) {
        if self.cursor_row != before {
            self.enter_unknown_rows();
        }
    }

    fn enter_unknown_rows(&mut self) {
        self.row = Row::unknown(self.screen_cols);
        self.is_blank_below = false;
    }

    /// One row down, scrolling at the bottom.
    fn enter_next_row(&mut self) {
        let is_at_bottom = self.cursor_row + 1 >= self.screen_rows;
        if is_at_bottom {
            self.record_viewport_scroll(1);
            self.cursor_row = self.screen_rows.saturating_sub(1);
        } else {
            self.cursor_row = self.cursor_row.saturating_add(1);
        }
        if is_at_bottom || self.is_blank_below {
            self.row = Row::blank(self.screen_cols);
        } else {
            self.enter_unknown_rows();
        }
    }

    pub(crate) fn print_cells(&mut self, width: u16, is_blank: bool) {
        self.advance_col(width);
        let end = if self.pending_wrap {
            self.screen_cols
        } else {
            self.cursor_col
        };
        self.row.fill(
            end.saturating_sub(width),
            width,
            !is_blank || self.has_background || self.is_reversed,
        );
    }

    /// EL, or ED for the cursor's row.
    pub(crate) fn erase_line(&mut self, mode: u16) {
        self.mark_display_dirty();
        match mode {
            0 => self.erase_from(self.cursor_col, u16::MAX),
            1 => self.erase_from(0, self.cursor_col.saturating_add(1)),
            2 | 3 => self.erase_from(0, u16::MAX),
            _ => {}
        }
    }

    pub(crate) fn erase_cells(&mut self, n: u16) {
        self.mark_display_dirty();
        self.erase_from(self.cursor_col, n);
    }

    /// Erased cells get the background color.
    fn erase_from(&mut self, col: u16, n: u16) {
        self.row.fill(col, n, self.has_background);
    }

    pub(crate) fn set_background(&mut self, has_background: bool) {
        self.has_background = has_background;
    }

    pub(crate) fn set_reversed(&mut self, is_reversed: bool) {
        self.is_reversed = is_reversed;
    }

    pub(crate) fn output_received(&mut self, bytes: &[u8]) {
        self.boundary.advance(bytes);
        self.is_screen_behind = true;
    }

    /// All output so far is on the screen, not only parsed.
    pub fn output_written(&mut self) {
        self.is_screen_behind = false;
    }

    /// Whether the output is at a point where something can be written in
    /// between: not within a sequence or a character, nor before the shell
    /// restores the cursor it saved, for which there is just one slot.
    pub fn is_between_sequences(&self) -> bool {
        self.boundary.is_at_end() && !self.is_cursor_saved
    }

    /// Whether the terminal's cursor is where we have it, and drawing there
    /// breaks nothing.
    pub fn can_draw_at_cursor(&self) -> bool {
        self.is_between_sequences() && !self.is_screen_behind
    }

    pub(crate) fn insert_cells(&mut self, n: u16) {
        self.mark_display_dirty();
        self.row.insert(self.cursor_col, n);
    }

    pub(crate) fn delete_cells(&mut self, n: u16) {
        self.mark_display_dirty();
        self.row.delete(self.cursor_col, n);
    }

    /// IL and DL.
    pub(crate) fn shift_lines(&mut self) {
        self.mark_display_dirty();
        self.enter_unknown_rows();
    }

    pub(crate) fn set_cursor(&mut self, row: u16, col: u16) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        let before = self.cursor_row;
        self.cursor_row = row;
        self.row_set += 1;
        self.cursor_col = col;
        self.clamp_cursor();
        self.moved_to_row(before);
    }

    pub(crate) fn advance_col(&mut self, n: u16) {
        self.mark_display_dirty();
        if n == 0 {
            return;
        }

        if self.screen_cols == 0 {
            self.cursor_col = self.cursor_col.saturating_add(n);
            return;
        }

        if !self.autowrap {
            self.pending_wrap = false;
            self.cursor_col = self
                .cursor_col
                .saturating_add(n)
                .min(self.screen_cols.saturating_sub(1));
            return;
        }

        if self.pending_wrap {
            self.wrap_to_next_line();
        }
        self.pending_wrap = false;

        let next_col = self.cursor_col.saturating_add(n);
        if next_col < self.screen_cols {
            self.cursor_col = next_col;
        } else if next_col == self.screen_cols {
            self.cursor_col = self.screen_cols - 1;
            self.pending_wrap = true;
        } else {
            self.wrap_to_next_line();
            if n < self.screen_cols {
                self.cursor_col = n;
            } else {
                self.cursor_col = self.screen_cols - 1;
                self.pending_wrap = true;
            }
        }
    }

    pub(crate) fn move_up(&mut self, n: u16) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        let before = self.cursor_row;
        self.cursor_row = before.saturating_sub(n);
        self.moved_to_row(before);
    }

    pub(crate) fn move_down(&mut self, n: u16) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        let before = self.cursor_row;
        self.cursor_row = before.saturating_add(n);
        self.clamp_cursor_row();
        self.moved_to_row(before);
    }

    pub(crate) fn move_forward(&mut self, n: u16) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        self.cursor_col = self.cursor_col.saturating_add(n);
        self.clamp_cursor_col();
    }

    pub(crate) fn move_back(&mut self, n: u16) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        self.cursor_col = self.cursor_col.saturating_sub(n);
    }

    pub(crate) fn set_col(&mut self, col: u16) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        self.cursor_col = col;
        self.clamp_cursor_col();
    }

    pub(crate) fn set_row(&mut self, row: u16) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        let before = self.cursor_row;
        self.cursor_row = row;
        self.row_set += 1;
        self.clamp_cursor_row();
        self.moved_to_row(before);
    }

    pub(crate) fn erase_display(&mut self, mode: u16) {
        if mode == 2 || mode == 3 {
            self.set_cursor(0, 0);
        }
        self.erase_line(mode);
        if mode != 1 {
            self.is_blank_below = !self.has_background;
        }
    }

    pub(crate) fn carriage_return(&mut self) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        self.cursor_col = 0;
    }

    pub(crate) fn line_feed(&mut self) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        self.enter_next_row();
    }

    pub(crate) fn backspace(&mut self) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        self.cursor_col = self.cursor_col.saturating_sub(1);
    }

    pub(crate) fn tab(&mut self) {
        self.mark_display_dirty();
        if self.pending_wrap {
            self.wrap_to_next_line();
            self.pending_wrap = false;
        }
        // Next tab stop: round up to next multiple of 8.
        // Saturating arithmetic prevents u16 overflow, and the max()
        // ensures monotonicity — tab never moves the cursor backward.
        let next = (self.cursor_col.saturating_add(8)) & !7;
        self.cursor_col = next.max(self.cursor_col);
        self.clamp_cursor_col();
    }

    pub(crate) fn save_cursor(&mut self) {
        self.is_cursor_saved = true;
        self.saved_cursor = Some(CursorSnapshot {
            row: self.cursor_row,
            col: self.cursor_col,
            screen_cols: self.screen_cols,
            pending_wrap: self.pending_wrap,
            autowrap: self.autowrap,
        });
    }

    pub(crate) fn restore_cursor(&mut self) {
        self.is_cursor_saved = false;
        self.mark_display_dirty();
        if let Some(snapshot) = self.saved_cursor {
            let before = self.cursor_row;
            self.cursor_row = snapshot.row;
            self.cursor_col = snapshot.col;
            self.autowrap = snapshot.autowrap;
            self.clamp_cursor();
            self.moved_to_row(before);
            self.pending_wrap = snapshot.pending_wrap
                && snapshot.autowrap
                && snapshot.screen_cols == self.screen_cols
                && self.cursor_col + 1 == self.screen_cols;
        }
    }

    pub(crate) fn reverse_index(&mut self) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        self.cursor_row = self.cursor_row.saturating_sub(1);
        self.enter_unknown_rows();
    }

    pub(crate) fn set_prompt_row(&mut self, row: u16) {
        self.prompt_row = Some(row);
    }

    pub(crate) fn set_in_prompt(&mut self, in_prompt: bool) {
        self.in_prompt = in_prompt;
    }

    pub(crate) fn set_cwd(&mut self, host: String, path: PathBuf) {
        if self.cwd.as_ref() != Some(&path) || self.cwd_host.as_ref() != Some(&host) {
            self.cwd = Some(path);
            self.cwd_host = Some(host);
            self.cwd_dirty = true;
        }
    }

    pub(crate) fn set_shell_env(&mut self, env: HashMap<String, String>) {
        if self.shell_env.as_ref() != Some(&env) {
            self.shell_env = Some(env);
            self.shell_env_dirty = true;
        }
    }

    /// Apply a shell-reported buffer state (typically from OSC 7770/7772).
    /// Raises `buffer_dirty` (signals "recompute suggestions") and
    /// `buffer_pending_display` (signals "wait for the matching redraw before
    /// placing the popup").
    pub(crate) fn set_command_buffer(&mut self, buffer: String, cursor: usize, is_signed: bool) {
        self.is_buffer_signed = is_signed;
        // Some save the cursor and never restore it. That is over by now.
        self.is_cursor_saved = false;
        let clamped = cursor.min(buffer.chars().count());
        self.command_buffer = Some(buffer);
        self.buffer_cursor = clamped;
        self.buffer_dirty = true;
        self.buffer_pending_display = true;
    }

    /// Resets buffer state to absent. `buffer_dirty` and `buffer_pending_display`
    /// describe events on the (now-cleared) buffer, so they are dropped here —
    /// otherwise a pending consumer would act on a stale event for a buffer that
    /// no longer exists. Mirrors `set_command_buffer`, which raises both flags.
    pub(crate) fn clear_command_buffer(&mut self) {
        self.command_buffer = None;
        self.buffer_cursor = 0;
        self.buffer_dirty = false;
        self.buffer_pending_display = false;
    }

    pub(crate) fn set_autowrap(&mut self, enabled: bool) {
        self.autowrap = enabled;
        if !enabled {
            self.pending_wrap = false;
        }
    }

    pub(crate) fn scroll_up(&mut self, rows: u16) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        self.enter_unknown_rows();
        self.record_viewport_scroll(rows);
    }

    pub(crate) fn scroll_down(&mut self, rows: u16) {
        self.mark_display_dirty();
        self.pending_wrap = false;
        self.enter_unknown_rows();
        if let Some(row) = self.prompt_row {
            let next = row.saturating_add(rows);
            self.prompt_row = (next < self.screen_rows).then_some(next);
        }
    }

    pub(crate) fn cursor_row(&self) -> u16 {
        self.cursor_row
    }

    fn clamp_cursor(&mut self) {
        self.clamp_cursor_row();
        self.clamp_cursor_col();
    }

    fn clamp_cursor_row(&mut self) {
        if self.screen_rows > 0 {
            self.cursor_row = self.cursor_row.min(self.screen_rows - 1);
        }
    }

    fn clamp_cursor_col(&mut self) {
        if self.screen_cols > 0 {
            self.cursor_col = self.cursor_col.min(self.screen_cols - 1);
        }
    }

    /// Marks the display dirty AND clears `buffer_pending_display` — every
    /// shell-driven mutation that advances the visible display funnels
    /// through here so the proxy's deferred-trigger gate can resolve once
    /// the redraw lands. CPR responses (`set_cursor_from_report`) and
    /// SIGWINCH (`update_dimensions`) intentionally bypass this helper
    /// because they reflect terminal state rather than a fresh redraw.
    fn mark_display_dirty(&mut self) {
        self.display_dirty = true;
        self.buffer_pending_display = false;
    }

    fn wrap_to_next_line(&mut self) {
        self.cursor_col = 0;
        self.enter_next_row();
    }

    fn record_viewport_scroll(&mut self, rows: u16) {
        if rows == 0 {
            return;
        }
        self.viewport_scroll_count = self.viewport_scroll_count.saturating_add(rows);
        self.scrolled += u64::from(rows);
        if let Some(row) = self.prompt_row {
            self.prompt_row = row.checked_sub(rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The terminal has the cursor at `real` (0-indexed), `requested` runs,
    /// the report comes in after `later`. Returns where we think it is.
    fn sync(requested: &str, later: &str, real: (u16, u16)) -> (u16, u16) {
        let mut parser = crate::TerminalParser::new(10, 40);
        parser.process_bytes(requested.as_bytes());
        parser.state_mut().enqueue_cpr(CprOwner::Ours);
        parser.process_bytes(later.as_bytes());
        let state = parser.state_mut();
        assert_eq!(state.claim_next_cpr(), Some(CprOwner::Ours));
        state.set_cursor_from_report(real.0 + 1, real.1 + 1);
        state.cursor_position()
    }

    #[test]
    fn a_cursor_report_counts_for_when_it_was_requested() {
        let prompt = "\r\x1b[Jdir\r\n$ ";
        assert_eq!(sync("a\r\n", "", (4, 0)), (4, 0));
        // The prompt was drawn before the report came.
        assert_eq!(sync("a\r\n", prompt, (1, 0)), (2, 2));
        assert_eq!(sync("a\r\n", prompt, (4, 0)), (5, 2));
        assert_eq!(sync("a\r\n", "$ ", (4, 0)), (4, 2));
        // The screen scrolled for us, for the terminal, or for both.
        let bottom = "\r\n".repeat(9);
        assert_eq!(sync(&bottom, prompt, (4, 0)), (5, 2));
        assert_eq!(sync("a\r\n", prompt, (9, 0)), (9, 2));
        assert_eq!(sync(&bottom, prompt, (9, 0)), (9, 2));
        // Clearing the screen puts the cursor at a known place.
        assert_eq!(sync("a\r\n", "\x1b[H\x1b[2J$ ", (4, 0)), (0, 2));
    }

    #[test]
    fn diagnostic_display_renders_adr_format() {
        // ADR 0007 commits to a colon-separated operator-visible shape so
        // shell-side diagnostics (`tracing::warn!("shell-side runtime
        // diagnostic: {diagnostic}")`) read cleanly in proxy logs. Pin each
        // arm against accidental `Debug`-vs-`Display` swaps or `:`→`=`
        // separator regressions. The Unknown arm has two sub-shapes
        // (empty-detail and present-detail) — both are covered.
        assert_eq!(
            Diagnostic::EnvTruncated {
                bytes_emitted: 65536
            }
            .to_string(),
            "env_truncated:65536"
        );
        assert_eq!(
            Diagnostic::ZleHookDisabled {
                widget_descriptor: "completion%3Afoo".into(),
            }
            .to_string(),
            "zle_hook_disabled:completion%3Afoo"
        );
        assert_eq!(
            Diagnostic::Unknown {
                code: "x".into(),
                detail: "".into(),
            }
            .to_string(),
            "x"
        );
        assert_eq!(
            Diagnostic::Unknown {
                code: "x".into(),
                detail: "y".into(),
            }
            .to_string(),
            "x:y"
        );
    }

    #[test]
    fn validate_cpr_accepts_valid_coordinates() {
        let state = TerminalState::new(24, 80);
        assert!(state.validate_cpr_coordinates(1, 1));
        assert!(state.validate_cpr_coordinates(24, 80));
        assert!(state.validate_cpr_coordinates(12, 40));
    }

    #[test]
    fn validate_cpr_rejects_zero_coordinates() {
        let state = TerminalState::new(24, 80);
        assert!(!state.validate_cpr_coordinates(0, 1));
        assert!(!state.validate_cpr_coordinates(1, 0));
        assert!(!state.validate_cpr_coordinates(0, 0));
    }

    #[test]
    fn validate_cpr_rejects_out_of_bounds() {
        let state = TerminalState::new(24, 80);
        // Row beyond screen
        assert!(!state.validate_cpr_coordinates(25, 1));
        // Col beyond screen
        assert!(!state.validate_cpr_coordinates(1, 81));
        // Both beyond screen
        assert!(!state.validate_cpr_coordinates(25, 81));
        // Absurd injected values
        assert!(!state.validate_cpr_coordinates(65535, 65535));
    }

    #[test]
    fn validate_cpr_boundary_values() {
        let state = TerminalState::new(24, 80);
        // Exactly at screen bounds (valid — 1-indexed)
        assert!(state.validate_cpr_coordinates(24, 80));
        // One past screen bounds (invalid)
        assert!(!state.validate_cpr_coordinates(25, 80));
        assert!(!state.validate_cpr_coordinates(24, 81));
    }

    #[test]
    fn restore_cursor_clamps_after_resize() {
        let mut state = TerminalState::new(24, 80);
        // Save cursor near bottom-right of large terminal
        state.set_cursor(23, 79);
        state.save_cursor();
        // Shrink terminal
        state.update_dimensions(12, 40);
        // Restore — should clamp to new bounds
        state.restore_cursor();
        let (row, col) = state.cursor_position();
        assert!(row < 12, "row {row} should be clamped below 12");
        assert!(col < 40, "col {col} should be clamped below 40");
    }

    #[test]
    fn restore_cursor_restores_autowrap_and_pending_wrap() {
        let mut state = TerminalState::new(3, 3);
        state.set_cursor(0, 2);
        state.advance_col(1);
        assert_eq!(state.cursor_position(), (0, 2));
        assert!(state.pending_wrap);
        assert!(state.autowrap);

        state.save_cursor();
        state.set_autowrap(false);
        state.set_cursor(1, 0);

        state.restore_cursor();
        assert_eq!(state.cursor_position(), (0, 2));
        assert!(state.pending_wrap);
        assert!(state.autowrap);

        state.advance_col(1);
        assert_eq!(state.cursor_position(), (1, 1));
    }

    #[test]
    fn restore_cursor_clears_pending_wrap_when_resize_invalidates_last_column() {
        let mut state = TerminalState::new(3, 3);
        state.set_cursor(0, 2);
        state.advance_col(1);
        assert_eq!(state.cursor_position(), (0, 2));
        assert!(state.pending_wrap);

        state.save_cursor();
        state.update_dimensions(3, 5);
        state.restore_cursor();

        state.advance_col(1);
        assert_eq!(state.cursor_position(), (0, 3));
    }

    #[test]
    fn tab_saturating_at_u16_max() {
        let mut state = TerminalState::new(24, 80);
        let before = u16::MAX - 2;
        state.cursor_col = before;
        state.tab();
        // Should not panic, wrap, or go backward — cursor clamped to screen bounds
        let (_, col) = state.cursor_position();
        assert!(col < 80);
    }

    #[test]
    fn tab_never_moves_backward() {
        // Verify the raw tab-stop computation never goes backward.
        // We use a width of 65535 so clamping is (width-1) = 65534.
        // When cursor_col already exceeds the clamp boundary, the final
        // position will be clamped down — that's correct, not "backward".
        let width: u16 = 65535;
        for start in [65530u16, 65533, 65535, 65528] {
            let mut state = TerminalState::new(24, width);
            state.cursor_col = start;
            let before = start.min(width - 1); // effective position before tab
            state.tab();
            let (_, after) = state.cursor_position();
            assert!(
                after >= before,
                "tab moved cursor backward: {before} -> {after}"
            );
        }
    }

    #[test]
    fn zero_dimensions_clamped_to_one() {
        let state = TerminalState::new(0, 0);
        let (rows, cols) = state.screen_dimensions();
        assert_eq!(rows, 1);
        assert_eq!(cols, 1);
    }

    #[test]
    fn update_dimensions_clamps_zero() {
        let mut state = TerminalState::new(24, 80);
        state.update_dimensions(0, 0);
        let (rows, cols) = state.screen_dimensions();
        assert_eq!(rows, 1);
        assert_eq!(cols, 1);
    }

    #[test]
    fn line_feed_at_bottom_records_scroll_and_moves_prompt_row() {
        let mut state = TerminalState::new(3, 10);
        state.set_cursor(2, 0);
        state.set_prompt_row(1);

        state.line_feed();

        assert_eq!(state.cursor_position(), (2, 0));
        assert_eq!(state.prompt_row(), Some(0));
        assert_eq!(state.take_viewport_scroll_count(), 1);
        assert_eq!(state.take_viewport_scroll_count(), 0);
    }

    #[test]
    fn printing_last_column_defers_autowrap_until_next_printable() {
        let mut state = TerminalState::new(3, 3);

        state.advance_col(1);
        state.advance_col(1);
        state.advance_col(1);

        assert_eq!(state.cursor_position(), (0, 2));
        assert_eq!(state.take_viewport_scroll_count(), 0);

        state.advance_col(1);

        assert_eq!(state.cursor_position(), (1, 1));
    }

    #[test]
    fn pending_autowrap_at_bottom_records_scroll_on_next_printable() {
        let mut state = TerminalState::new(2, 3);
        state.set_cursor(1, 2);

        state.advance_col(1);
        assert_eq!(state.cursor_position(), (1, 2));
        assert_eq!(state.take_viewport_scroll_count(), 0);

        state.advance_col(1);

        assert_eq!(state.cursor_position(), (1, 1));
        assert_eq!(state.take_viewport_scroll_count(), 1);
    }

    #[test]
    fn cpr_queue_empty_by_default() {
        let state = TerminalState::new(24, 80);
        assert_eq!(state.cpr_queue_len(), 0);
    }

    #[test]
    fn enqueue_then_claim_returns_owner() {
        let mut state = TerminalState::new(24, 80);
        state.enqueue_cpr(CprOwner::Ours);
        assert_eq!(state.cpr_queue_len(), 1);
        assert_eq!(state.claim_next_cpr(), Some(CprOwner::Ours));
        assert_eq!(state.cpr_queue_len(), 0);
    }

    #[test]
    fn claim_returns_none_when_empty() {
        let mut state = TerminalState::new(24, 80);
        assert_eq!(state.claim_next_cpr(), None);
    }

    #[test]
    fn interleaved_enqueue_claims_in_fifo_order() {
        let mut state = TerminalState::new(24, 80);
        state.enqueue_cpr(CprOwner::Ours);
        state.enqueue_cpr(CprOwner::Shell);
        state.enqueue_cpr(CprOwner::Ours);
        assert_eq!(state.claim_next_cpr(), Some(CprOwner::Ours));
        assert_eq!(state.claim_next_cpr(), Some(CprOwner::Shell));
        assert_eq!(state.claim_next_cpr(), Some(CprOwner::Ours));
        assert_eq!(state.claim_next_cpr(), None);
    }

    #[test]
    fn enqueue_returns_unique_tokens() {
        let mut state = TerminalState::new(24, 80);
        let a = state.enqueue_cpr(CprOwner::Ours);
        let b = state.enqueue_cpr(CprOwner::Shell);
        assert_ne!(a, b);
    }

    #[test]
    fn rollback_removes_matching_token() {
        let mut state = TerminalState::new(24, 80);
        let token = state.enqueue_cpr(CprOwner::Ours);
        assert!(state.rollback_cpr(token));
        assert_eq!(state.cpr_queue_len(), 0);
    }

    #[test]
    fn rollback_returns_false_when_already_claimed() {
        let mut state = TerminalState::new(24, 80);
        let token = state.enqueue_cpr(CprOwner::Ours);
        let _ = state.claim_next_cpr();
        assert!(!state.rollback_cpr(token));
    }

    #[test]
    fn rollback_locates_entry_after_earlier_pops() {
        let mut state = TerminalState::new(24, 80);
        state.enqueue_cpr(CprOwner::Shell);
        let target = state.enqueue_cpr(CprOwner::Ours);
        state.enqueue_cpr(CprOwner::Shell);
        // Task A pops the first Shell entry.
        assert_eq!(state.claim_next_cpr(), Some(CprOwner::Shell));
        assert!(state.rollback_cpr(target));
        assert_eq!(state.cpr_queue_len(), 1);
        assert_eq!(state.claim_next_cpr(), Some(CprOwner::Shell));
    }

    #[test]
    fn prune_stale_drops_zero_when_all_fresh() {
        let mut state = TerminalState::new(24, 80);
        state.enqueue_cpr(CprOwner::Ours);
        state.enqueue_cpr(CprOwner::Shell);
        let dropped = state.prune_stale_cpr(Duration::from_secs(30));
        assert_eq!(dropped, 0);
        assert_eq!(state.cpr_queue_len(), 2);
    }

    #[test]
    fn prune_stale_drops_old_entries_only() {
        let mut state = TerminalState::new(24, 80);
        state.enqueue_cpr(CprOwner::Ours);
        // Ensure the first entry is measurably "old" before the second push.
        std::thread::sleep(Duration::from_millis(15));
        state.enqueue_cpr(CprOwner::Shell);
        // Prune anything older than 10ms — should drop only the first.
        let dropped = state.prune_stale_cpr(Duration::from_millis(10));
        assert_eq!(dropped, 1);
        assert_eq!(state.cpr_queue_len(), 1);
        assert_eq!(state.claim_next_cpr(), Some(CprOwner::Shell));
    }

    #[test]
    fn buffer_pending_display_initially_false() {
        let state = TerminalState::new(24, 80);
        assert!(!state.buffer_pending_display());
    }

    #[test]
    fn buffer_pending_display_set_by_buffer_update() {
        let mut state = TerminalState::new(24, 80);
        state.set_command_buffer("git ".to_string(), 4, false);
        assert!(state.buffer_pending_display());
        assert!(state.take_buffer_dirty());
    }

    #[test]
    fn buffer_pending_display_cleared_by_display_op_after_buffer_update() {
        let mut state = TerminalState::new(24, 80);
        state.set_command_buffer("git ".to_string(), 4, false);
        assert!(state.buffer_pending_display());
        state.advance_col(1);
        assert!(
            !state.buffer_pending_display(),
            "advance_col must clear the pending-display flag (representative of any op that funnels through mark_display_dirty)"
        );
    }

    #[test]
    fn buffer_pending_display_re_armed_by_subsequent_buffer_update() {
        let mut state = TerminalState::new(24, 80);
        state.set_command_buffer("git ".to_string(), 4, false);
        state.advance_col(1);
        assert!(!state.buffer_pending_display());
        state.set_command_buffer("git c".to_string(), 5, false);
        assert!(state.buffer_pending_display());
    }

    #[test]
    fn buffer_pending_display_unaffected_by_take_buffer_dirty() {
        let mut state = TerminalState::new(24, 80);
        state.set_command_buffer("git ".to_string(), 4, false);
        let _ = state.take_buffer_dirty();
        assert!(
            state.buffer_pending_display(),
            "draining buffer_dirty must not advance the pending-display flag"
        );
    }

    #[test]
    fn buffer_pending_display_via_process_bytes_osc_then_print() {
        // OSC sets the flag, the printable byte after it clears the flag — this
        // is the in-frame fast path the proxy relies on.
        let mut p = crate::TerminalParser::new(24, 80);
        p.process_bytes(b"\x1b]7770;3;git\x07x");
        assert!(!p.state().buffer_pending_display());
    }

    #[test]
    fn clear_command_buffer_resets_dirty_and_pending_flags() {
        let mut state = TerminalState::new(24, 80);
        state.set_command_buffer("git ".to_string(), 4, false);
        assert!(state.buffer_pending_display());
        state.clear_command_buffer();
        assert!(!state.take_buffer_dirty());
        assert!(!state.buffer_pending_display());
    }

    #[test]
    fn shell_env_dirty_tracks_snapshot_changes_only() {
        let mut state = TerminalState::new(24, 80);
        let first = HashMap::from([("AWS_REGION".to_string(), "us-east-1".to_string())]);
        let second = HashMap::from([("AWS_PROFILE".to_string(), "loftyworks-pay-dev".to_string())]);

        assert!(!state.take_shell_env_dirty());
        state.set_shell_env(first.clone());
        assert!(state.take_shell_env_dirty());
        assert!(!state.take_shell_env_dirty());

        state.set_shell_env(first);
        assert!(
            !state.take_shell_env_dirty(),
            "unchanged env snapshot must not retrigger completion"
        );

        state.set_shell_env(second);
        assert!(state.take_shell_env_dirty());
    }

    #[test]
    fn predict_command_buffer_does_not_set_or_clear_pending_display() {
        let mut state = TerminalState::new(24, 80);
        // From clean state, predict must not arm the flag.
        state.predict_command_buffer("ls".to_string(), 2);
        assert!(!state.buffer_pending_display());
        // With the flag armed by a prior shell report, predict must not clear it.
        state.set_command_buffer("git ".to_string(), 4, false);
        assert!(state.buffer_pending_display());
        state.predict_command_buffer("git st".to_string(), 6);
        assert!(state.buffer_pending_display());
    }

    #[test]
    fn check_and_set_legacy_osc7770_warned_is_one_shot() {
        let mut s = TerminalState::new(24, 80);
        assert!(
            s.check_and_set_legacy_osc7770_warned(),
            "first call returns true"
        );
        assert!(
            !s.check_and_set_legacy_osc7770_warned(),
            "second call returns false"
        );
        assert!(
            !s.check_and_set_legacy_osc7770_warned(),
            "third call still false"
        );
        s.update_dimensions(48, 120);
        assert!(
            !s.check_and_set_legacy_osc7770_warned(),
            "resize must not reset"
        );
    }
}
