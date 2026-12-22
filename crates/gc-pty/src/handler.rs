use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gc_buffer::{byte_to_char_offset, char_to_byte_offset, parse_command_context, CommandContext};
use gc_config::{Background, DescriptionBoxMode, GhostTextMode};
use gc_overlay::types::{
    OverlayState, PopupLayout, DEFAULT_MAX_POPUP_WIDTH, DEFAULT_MAX_VISIBLE,
    DEFAULT_MIN_POPUP_WIDTH,
};
use gc_overlay::{
    clear_detail_box, clear_popup, compute_detail_layout, description_overflows_main_popup,
    detail_lines, popup_additional_scroll_deficit, render_detail_lines, render_indicator_row,
    DetailLayout, FeedbackKind, PopupTheme,
};
use gc_parser::{CommandEvent, TerminalParser};
use gc_suggest::latency;
use gc_suggest::preview::PreviewTarget;
use gc_suggest::{SpecCacheSweep, Suggestion, SuggestionEngine};
use gc_terminal::TerminalProfile;
use tokio::sync::{mpsc, Notify};

use crate::commands::{CommandRecorder, Recorded};
use crate::crash;
use crate::dynamic_result::{DynamicResult, ProviderTag};
use crate::feedback::AsyncFeedback;
use crate::ghost::{typed_line, GhostText};
use crate::input::{ArrowDir, Chord, KeyEvent, ALT_AMBIGUOUS};
use crate::preview::{Preview, Previews};

/// The keys bound to one action.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeySet(Vec<KeyEvent>);

impl KeySet {
    /// Whether `key` is one of the bound keys. Compares logical keys, so an
    /// `arrow_up` binding matches whichever encoding the terminal sent.
    fn matches(&self, key: &KeyEvent) -> bool {
        self.0.iter().any(|bound| bound.is_same_key(key))
    }
}

impl From<KeyEvent> for KeySet {
    fn from(key: KeyEvent) -> Self {
        Self(vec![key])
    }
}

/// Resolved keybindings — each action maps to the keys that run it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keybindings {
    pub accept: KeySet,
    pub accept_and_enter: KeySet,
    pub accept_common_prefix: KeySet,
    pub accept_word: KeySet,
    pub accept_ghost_text: KeySet,
    pub dismiss: KeySet,
    pub navigate_up: KeySet,
    pub navigate_down: KeySet,
    pub page_up: KeySet,
    pub page_down: KeySet,
    pub first: KeySet,
    pub last: KeySet,
    pub toggle_detail: KeySet,
    pub trigger: KeySet,
}

impl Default for Keybindings {
    fn default() -> Self {
        Self::from_config(&gc_config::KeybindingsConfig::default())
            .expect("default key names are valid")
    }
}

impl Keybindings {
    pub fn from_config(config: &gc_config::KeybindingsConfig) -> anyhow::Result<Self> {
        let keys = |list: &gc_config::KeyList| -> anyhow::Result<KeySet> {
            let keys: anyhow::Result<_> = list.0.iter().map(|name| parse_key_name(name)).collect();
            Ok(KeySet(keys?))
        };
        Ok(Self {
            accept: keys(&config.accept)?,
            accept_and_enter: keys(&config.accept_and_enter)?,
            accept_common_prefix: keys(&config.accept_common_prefix)?,
            accept_word: keys(&config.accept_word)?,
            accept_ghost_text: keys(&config.accept_ghost_text)?,
            dismiss: keys(&config.dismiss)?,
            navigate_up: keys(&config.navigate_up)?,
            navigate_down: keys(&config.navigate_down)?,
            page_up: keys(&config.page_up)?,
            page_down: keys(&config.page_down)?,
            first: keys(&config.first)?,
            last: keys(&config.last)?,
            toggle_detail: keys(&config.toggle_detail)?,
            trigger: keys(&config.trigger)?,
        })
    }
}

/// Parse a human-readable key name into a `KeyEvent`.
///
/// Supported names (case-insensitive):
/// `tab`, `shift+tab`, `enter`, `escape`, `backspace`, `ctrl+space`, `ctrl+/`,
/// `arrow_up`, `arrow_down`, `arrow_left`, `arrow_right` (also with `ctrl+` and
/// `alt+`), `page_up`, `page_down`, `home`, `end`, `ctrl+a`-`ctrl+z`,
/// `alt+<character>`, `alt+space`, `alt+enter`, `alt+backspace`, `f1`-`f12`
pub fn parse_key_name(name: &str) -> anyhow::Result<KeyEvent> {
    let chord = |c| Ok(KeyEvent::Chord(c, Vec::new()));
    match name.trim().to_lowercase().as_str() {
        "shift+tab" => chord(Chord::ShiftTab),
        "page_up" => Ok(KeyEvent::PageUp),
        "page_down" => Ok(KeyEvent::PageDown),
        "home" => Ok(KeyEvent::Home),
        "end" => Ok(KeyEvent::End),
        "tab" => Ok(KeyEvent::Tab),
        "enter" => Ok(KeyEvent::Enter),
        "escape" => Ok(KeyEvent::Escape),
        "backspace" => Ok(KeyEvent::Backspace),
        "ctrl+space" => Ok(KeyEvent::CtrlSpace),
        "ctrl+/" => Ok(KeyEvent::CtrlSlash),
        "arrow_up" => Ok(KeyEvent::ArrowUp),
        "arrow_down" => Ok(KeyEvent::ArrowDown),
        "arrow_left" => Ok(KeyEvent::ArrowLeft),
        "arrow_right" => Ok(KeyEvent::ArrowRight),
        other => {
            if let Some(n) = other.strip_prefix('f').and_then(|n| n.parse().ok()) {
                if (1..=12).contains(&n) {
                    return chord(Chord::F(n));
                }
            }
            if let Some(c) = other.strip_prefix("alt+") {
                return chord(parse_alt_key(c)?);
            }
            if let Some(dir) = other.strip_prefix("ctrl+").and_then(parse_arrow_name) {
                return chord(Chord::CtrlArrow(dir));
            }
            if let Some(c) = other.strip_prefix("ctrl+") {
                if let Some(ch) = c.chars().next() {
                    if c.len() == 1 && ch.is_ascii_lowercase() {
                        match ch {
                            'c' => anyhow::bail!("ctrl+c is reserved for SIGINT — cannot be used as a keybinding"),
                            'd' => anyhow::bail!("ctrl+d is reserved for EOF — cannot be used as a keybinding"),
                            'z' => anyhow::bail!("ctrl+z is reserved for SIGTSTP — cannot be used as a keybinding"),
                            's' => anyhow::bail!("ctrl+s is reserved for flow control (XOFF) — cannot be used as a keybinding"),
                            'q' => anyhow::bail!("ctrl+q is reserved for flow control (XON) — cannot be used as a keybinding"),
                            'i' => anyhow::bail!("ctrl+i produces the same byte as Tab (0x09) — use 'tab' instead"),
                            'm' => anyhow::bail!("ctrl+m produces the same byte as Enter (0x0D) — use 'enter' instead"),
                            _ => return Ok(KeyEvent::Ctrl(ch)),
                        }
                    }
                }
                anyhow::bail!(
                    "ctrl+ must be followed by a single letter (a-z), got: {:?}",
                    c
                );
            }
            anyhow::bail!("unknown key name: {:?}", other)
        }
    }
}

fn parse_arrow_name(name: &str) -> Option<ArrowDir> {
    match name {
        "arrow_up" => Some(ArrowDir::Up),
        "arrow_down" => Some(ArrowDir::Down),
        "arrow_left" => Some(ArrowDir::Left),
        "arrow_right" => Some(ArrowDir::Right),
        _ => None,
    }
}

/// The part of an `alt+…` key name after the plus.
fn parse_alt_key(name: &str) -> anyhow::Result<Chord> {
    if let Some(dir) = parse_arrow_name(name) {
        return Ok(Chord::AltArrow(dir));
    }
    let mut chars = name.chars();
    let c = match (name, chars.next(), chars.next()) {
        ("space", ..) => ' ',
        ("enter", ..) => '\r',
        ("backspace", ..) => '\x7F',
        (_, Some(c), None) if c.is_ascii_graphic() => c,
        _ => anyhow::bail!(
            "alt+ must be followed by a single ASCII character, an arrow, space, \
             enter or backspace, got: {:?}",
            name
        ),
    };
    if ALT_AMBIGUOUS.contains(&c) {
        anyhow::bail!(
            "alt+{c} sends the bytes that start a terminal escape sequence — \
             cannot be used as a keybinding"
        );
    }
    Ok(Chord::Alt(c))
}

/// Snapshot of command context at generator-spawn time, so merge-time can
/// decide whether in-flight results still match the user's current buffer.
/// `spawned_current_word` is `Some` only for generators whose subprocess/JS
/// inputs can depend on the live word (e.g. script templates with
/// `{current_token}` or JS runtime generators that receive `searchTerm`).
#[derive(Debug, Clone)]
struct DynamicCtxSnapshot {
    command: Option<String>,
    args: Vec<String>,
    preceding_flag: Option<String>,
    word_index: usize,
    /// The `current_word` at spawn time, but ONLY when a generator depends
    /// on its value. `None` for generators that treat `current_word` purely
    /// as a fuzzy-filter prefix (git branches, plain scripts, filesystem).
    spawned_current_word: Option<String>,
}

impl DynamicCtxSnapshot {
    fn capture(ctx: &gc_buffer::CommandContext, uses_current_word: bool) -> Self {
        Self {
            command: ctx.command.clone(),
            args: ctx.args.clone(),
            preceding_flag: ctx.preceding_flag.clone(),
            word_index: ctx.word_index,
            spawned_current_word: if uses_current_word {
                Some(ctx.current_word.clone())
            } else {
                None
            },
        }
    }

    /// Returns true if `current` represents a different completion site than
    /// the site this snapshot was taken at — in which case in-flight results
    /// are stale and must not be merged.
    fn is_stale_against(&self, current: &gc_buffer::CommandContext) -> bool {
        if self.command != current.command
            || self.args != current.args
            || self.preceding_flag != current.preceding_flag
            || self.word_index != current.word_index
        {
            return true;
        }
        // Generators that capture current_word feed it into their spawned
        // command or JS host context. Prefix extension is unsound because
        // those result sets are not guaranteed to have a superset/subset
        // relationship. Any change means the results came from a different
        // invocation.
        if let Some(ref spawned_word) = self.spawned_current_word {
            if spawned_word != &current.current_word {
                return true;
            }
        }
        false
    }
}

/// Outcome of the staleness check shared by `try_merge_dynamic` and
/// `apply_block_result`.
enum MergeFreshness {
    /// Spawn-time context still matches the live buffer; merge with the
    /// returned live context.
    Fresh { ctx: CommandContext, cwd: PathBuf },
    /// Buffer drifted — drop the results and repaint.
    Stale,
    /// Parser lock was poisoned; caller should bail without rendering.
    PoisonedLock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OverlayRenderToken(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OverlayCleanupToken(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OverlayWriteTicket {
    pub(crate) epoch: u64,
    pub(crate) render_token: Option<OverlayRenderToken>,
    pub(crate) cleanup_token: Option<OverlayCleanupToken>,
}

#[derive(Debug, Clone)]
struct PendingOverlayRender {
    token: OverlayRenderToken,
    layout: PopupLayout,
    detail_layout: Option<DetailLayout>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CleanupScope {
    /// Cleanup bytes clear both the main popup and the detail box.
    MainAndDetail,
    /// Cleanup bytes clear only the detail box; the main popup layout
    /// remains committed (e.g. runtime description-box disable).
    DetailOnly,
}

/// Runtime state for the detail-box debounce window, grouped so the
/// invariants ("clearing one of these fields without the others can leave a
/// stale displayed index resolving to a now-mismatched suggestion") are
/// reset together via `DetailDebounceState::reset`.
#[derive(Debug, Default)]
struct DetailDebounceState {
    /// Selected index whose description is currently displayed in the
    /// detail box. Diverges from `overlay.selected` during the debounce
    /// window; reconciled when the timer fires or on the next render past
    /// `detail_box_debounce_ms`.
    displayed_idx: Option<usize>,
    /// Monotonic timestamp of the first selection change in the current
    /// detail update window. Used together with `detail_box_debounce_ms` to
    /// throttle rapid arrow navigation into at most one detail repaint per
    /// window.
    last_change_at: Option<Instant>,
    /// Set to `true` while a debounce timer is in flight so we don't spawn
    /// duplicates while the user is hammering arrow keys.
    pending: bool,
}

impl DetailDebounceState {
    fn reset(&mut self) {
        self.displayed_idx = None;
        self.last_change_at = None;
        self.pending = false;
    }
}

#[derive(Debug, Clone)]
struct PendingOverlayCleanup {
    token: OverlayCleanupToken,
    scope: CleanupScope,
}

/// How long the box keeps showing the previous selection while the preview of
/// the new one loads.
const PREVIEW_GRACE_MS: u64 = 150;

#[derive(Debug, Clone, Copy)]
struct OverlayRect {
    start_row: u16,
    start_col: u16,
    width: u16,
    height: u16,
}

impl OverlayRect {
    fn from_popup(layout: &PopupLayout) -> Self {
        Self {
            start_row: layout.start_row,
            start_col: layout.start_col,
            width: layout.width,
            height: layout.height,
        }
    }

    fn from_detail(layout: &DetailLayout) -> Self {
        Self {
            start_row: layout.start_row,
            start_col: layout.start_col,
            width: layout.width,
            height: layout.height,
        }
    }

    fn crash_area(self) -> crash::Area {
        crash::Area {
            row: self.start_row,
            col: self.start_col,
            width: self.width,
            height: self.height,
        }
    }
}

fn detail_layout_after_scroll(layout: &DetailLayout, scroll: u16) -> Option<DetailLayout> {
    if layout.width == 0 || layout.height == 0 {
        return None;
    }
    if scroll == 0 {
        return Some(layout.clone());
    }

    let end_row = layout.start_row.saturating_add(layout.height);
    if scroll >= end_row {
        return None;
    }

    let clipped_rows = scroll.saturating_sub(layout.start_row);
    let height = layout.height.saturating_sub(clipped_rows);
    if height == 0 {
        return None;
    }

    Some(DetailLayout {
        start_row: layout.start_row.saturating_sub(scroll),
        height,
        ..layout.clone()
    })
}

fn clear_detail_box_uncovered_by(buf: &mut Vec<u8>, layout: &DetailLayout, covers: &[OverlayRect]) {
    if layout.width == 0 || layout.height == 0 {
        return;
    }

    gc_overlay::ansi::save_cursor(buf);
    let target_col_end = layout.start_col.saturating_add(layout.width);
    for row_offset in 0..layout.height {
        let row = layout.start_row.saturating_add(row_offset);
        let mut spans = vec![(layout.start_col, target_col_end)];

        for cover in covers {
            if cover.width == 0 || cover.height == 0 {
                continue;
            }
            let cover_row_end = cover.start_row.saturating_add(cover.height);
            if row < cover.start_row || row >= cover_row_end {
                continue;
            }

            let cover_col_start = cover.start_col;
            let cover_col_end = cover.start_col.saturating_add(cover.width);
            if cover_col_end <= cover_col_start {
                continue;
            }

            let mut next_spans = Vec::with_capacity(spans.len() + 1);
            for (span_start, span_end) in spans {
                if cover_col_end <= span_start || cover_col_start >= span_end {
                    next_spans.push((span_start, span_end));
                    continue;
                }
                if cover_col_start > span_start {
                    next_spans.push((span_start, cover_col_start.min(span_end)));
                }
                if cover_col_end < span_end {
                    next_spans.push((cover_col_end.max(span_start), span_end));
                }
            }
            spans = next_spans;
            if spans.is_empty() {
                break;
            }
        }

        for (span_start, span_end) in spans {
            if span_end <= span_start {
                continue;
            }
            gc_overlay::ansi::move_to(buf, row, span_start);
            for _ in span_start..span_end {
                buf.push(b' ');
            }
        }
    }
    gc_overlay::ansi::restore_cursor(buf);
}

/// Result of `InputHandler::prepare_trigger_with_block`.
///
/// When a high-priority async generator is pending and `render_block_ms > 0`,
/// the debounce loop receives `NeedsBlock` and awaits the bounded window
/// *outside* the `std::sync::Mutex` lock so Tokio can schedule other tasks
/// during the wait. On timeout or fast-completion the loop re-acquires the
/// lock to call `apply_block_result`.
pub enum TriggerPrepared {
    /// Sync-only suggestions were painted (or the trigger was a no-op). No
    /// further action needed from the caller.
    Painted,
    /// Sync suggestions were painted and a high-priority async generator is
    /// pending. The caller should await `rx` up to `block_ms`, then call
    /// `apply_block_result` under the handler lock.
    NeedsBlock {
        /// Receiver to `await` for the async generator's results.
        rx: mpsc::Receiver<DynamicResult>,
        /// Sync-only suggestions already painted. Used for merging.
        sync_suggestions: Vec<Suggestion>,
        /// Maximum wait duration.
        block_ms: u64,
        /// Cursor geometry for the follow-up render.
        cursor_row: u16,
        cursor_col: u16,
        screen_rows: u16,
        screen_cols: u16,
        /// Fingerprint to stamp on `last_trigger_fingerprint` after a
        /// successful merge render.
        fingerprint: TriggerFingerprint,
        /// Current word at trigger time. Passed to `apply_block_result` so
        /// the merge step filters/ranks the combined pool against the user's
        /// query (mirrors the empty-vs-non-empty branch in `try_merge_dynamic`).
        current_word: String,
    },
}

pub struct InputHandler {
    engine: Arc<SuggestionEngine>,
    overlay: OverlayState,
    suggestions: Vec<Suggestion>,
    last_layout: Option<PopupLayout>,
    visible: bool,
    trigger_requested: bool,
    max_visible: usize,
    // Small Vec<char>: at ~4-element cardinality a linear scan beats hashing.
    trigger_chars: Vec<char>,
    debounce_suppressed: bool,
    auto_trigger: bool,
    keybindings: Keybindings,
    theme: PopupTheme,
    /// The themes for a dark and a light background while the preset is
    /// `auto`; `theme` is a copy of one of them.
    auto_themes: Option<[PopupTheme; 2]>,
    /// The terminal's background as last reported.
    background: Background,
    /// Per-spawn timeout (ms) applied to async script / git generators.
    /// Populated via [`InputHandler::with_suggest_config`] during builder
    /// phase, defaulting to [`DEFAULT_GENERATOR_TIMEOUT_MS`] when unset.
    generator_timeout_ms: u64,
    dynamic_rx: Option<mpsc::Receiver<DynamicResult>>,
    dynamic_task: Option<tokio::task::JoinHandle<()>>,
    dynamic_notify: Arc<Notify>,
    feedback_tick_notify: Arc<Notify>,
    feedback: AsyncFeedback,
    feedback_dismiss_ms: u16,
    pending_failed: Vec<String>,
    pending_empty_count: usize,
    /// Command context snapshot captured when generators were spawned.
    /// Consulted by `check_merge_staleness` (called from both
    /// `try_merge_dynamic` and `apply_block_result`) to drop stale results
    /// when the user's editing has changed WHICH generator would now apply.
    /// We compare command + args (subcommand path) + preceding_flag +
    /// word_index. `current_word` is also compared, but ONLY when a generator
    /// depends on it literally (script_template with `{current_token}`); for
    /// generators that treat it as a fuzzy-filter prefix, typing more
    /// characters still lets results merge and re-rank.
    /// See `DynamicCtxSnapshot::capture` and `is_stale_against`.
    dynamic_ctx: Option<DynamicCtxSnapshot>,
    /// Directory the last generators were spawned for. File rows are
    /// relative to it.
    dynamic_cwd: Option<PathBuf>,
    terminal_profile: TerminalProfile,
    /// Accumulated viewport scroll caused by popup rendering. Persists across
    /// dismiss/re-trigger cycles because overlay-owned viewport scroll is permanent.
    /// Parser-observed shell scrolls are already reflected in `TerminalState`
    /// and must not be stored here. Reset when a CPR sync corrects the parser's
    /// cursor position (new prompt).
    overlay_scroll_deficit: u16,
    /// Fingerprint (buffer hash + cursor offset + shell env hash) of the last trigger that
    /// produced a visible popup. Used as an idempotency guard in the trigger
    /// paths (`InputHandler::trigger` and `prepare_trigger_with_block`/
    /// `apply_block_result`): when a new trigger arrives with an unchanged
    /// buffer AND the popup is still visible, we skip re-running
    /// `suggest_sync` because (1) it would produce the same suggestions —
    /// wasted work, and (2) an empty-sync + no-generators result would
    /// silently dismiss a popup populated by a prior trigger's async merge.
    /// See the bug-repro test `test_trigger_idempotent_when_buffer_unchanged`.
    /// Reset by `dismiss()` so ESC-then-retrigger on the same buffer still works.
    last_trigger_fingerprint: Option<TriggerFingerprint>,
    /// Monotonic counter ticked by both `trigger()` and
    /// `prepare_trigger_with_block()` before the new sync pass runs.
    /// `spawn_generators` snapshots it into `spawned_generation`;
    /// `check_merge_staleness` compares the two so async results spawned for
    /// an earlier buffer get dropped instead of merged.
    buffer_generation: u64,
    /// Generation counter snapshotted at `spawn_generators` time.
    /// `try_merge_dynamic` compares this against `buffer_generation` to drop
    /// results from a task spawned for an earlier buffer state.
    spawned_generation: u64,
    /// Maximum time (ms) to wait for a high-priority async generator before
    /// painting sync-only results. 0 disables bounded blocking (paint immediately).
    /// Set from `config.popup.render_block_ms` during the builder phase.
    render_block_ms: u64,
    /// Lower bound for popup width (display columns). Set from
    /// `config.popup.min_width`. Defaults to [`DEFAULT_MIN_POPUP_WIDTH`].
    min_popup_width: u16,
    /// Upper bound for popup width (display columns). Set from
    /// `config.popup.max_width`. Defaults to [`DEFAULT_MAX_POPUP_WIDTH`].
    max_popup_width: u16,
    /// Adjacent description-box mode (off / side). When `Side` an extra
    /// box is rendered next to the main popup with the selected suggestion's
    /// full wrapped description.
    detail_box_mode: DescriptionBoxMode,
    /// Maximum width (display columns) reserved for the detail box.
    detail_box_max_width: u16,
    /// Maximum number of wrapped lines in the detail box.
    detail_box_lines: u16,
    /// Debounce window (ms) for detail-box updates on selection change.
    detail_box_debounce_ms: u64,
    /// Layout of the most recently rendered detail box. Cleared with popup
    /// teardown or by detail-only cleanup when the description box is disabled;
    /// write acknowledgement controls when the committed layout is released.
    last_detail_layout: Option<DetailLayout>,
    /// Notify fired by a spawned timer when the detail-box debounce window
    /// has elapsed; the proxy listens to trigger a re-render.
    detail_redraw_notify: Arc<Notify>,
    /// Detail-box debounce runtime state. Grouped so the three correlated
    /// fields reset together via `DetailDebounceState::reset` — clearing one
    /// without the others can leave a stale `displayed_idx` pointing at a
    /// reranked suggestion.
    detail_debounce: DetailDebounceState,
    /// Wrapping epoch stamp for overlay-owned bytes. Proxy tasks stamp render
    /// buffers with this value and drop them if shell output advances it before
    /// the buffer reaches stdout.
    output_epoch: u64,
    /// Monotonic token source for popup render buffers staged by `render_at`.
    overlay_render_generation: u64,
    /// Layout/scroll state for the latest render buffer. Committed only after
    /// the proxy writes that exact buffer to stdout.
    pending_overlay_render: Option<PendingOverlayRender>,
    /// Monotonic token source for popup cleanup buffers staged by teardown.
    overlay_cleanup_generation: u64,
    /// Pending acknowledgement for cleanup bytes that clear committed overlay layouts.
    pending_overlay_cleanup: Option<PendingOverlayCleanup>,
    /// When `true`, the accept key (Tab) accepts the top-ranked suggestion even
    /// when the user has not navigated yet (`overlay.selected == None`), instead
    /// of forwarding a literal tab to the shell. Opt-in via
    /// `config.popup.tab_accepts_top`; default `false` preserves the historical
    /// "navigate first, then accept" flow. See issue #150.
    ///
    /// Deliberately scoped to the `accept` action only. With the default
    /// bindings (`accept` = Tab, `accept_and_enter` = Enter) this means Enter
    /// still runs the command line — because it is a separate binding — so a
    /// stray Enter never silently accepts a suggestion the user meant to run
    /// verbatim. (Rebinding the `accept` action itself onto Enter makes Enter
    /// the accept key, which then accepts the top item; the dispatch checks
    /// `accept` before `accept_and_enter`.)
    tab_accepts_top: bool,
    /// Git and provider generators that panicked. They stay off for the rest
    /// of the session. (The engine keeps track of script generators.)
    crashed_providers: Arc<Mutex<Vec<ProviderTag>>>,
    /// Set once the proxy has switched to passthrough: never draw again.
    retired: bool,
    /// `config.popup.wrap_navigation`.
    wrap_navigation: bool,
    previews: Previews,
    commands: CommandRecorder,
    /// Directory that the suggestions were computed in.
    suggest_cwd: PathBuf,
    /// Text of the suggestion `accept_word` just took a word from, when the
    /// user had selected it. Typing the word closes the popup and the next
    /// trigger rebuilds it; this puts the selection back, so that repeated
    /// presses keep walking the same suggestion. Any other key clears it.
    word_accept_target: Option<String>,
    ghost: GhostText,
}

impl InputHandler {
    pub fn new(spec_dirs: &[PathBuf], terminal_profile: TerminalProfile) -> anyhow::Result<Self> {
        Self::new_with_embedded(spec_dirs, terminal_profile, spec_dirs.is_empty())
    }

    pub fn new_with_embedded(
        spec_dirs: &[PathBuf],
        terminal_profile: TerminalProfile,
        include_embedded: bool,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            engine: Arc::new(SuggestionEngine::new_with_embedded(
                spec_dirs,
                include_embedded,
            )?),
            overlay: OverlayState::new(),
            suggestions: Vec::new(),
            last_layout: None,
            visible: false,
            trigger_requested: false,
            max_visible: DEFAULT_MAX_VISIBLE,
            trigger_chars: DEFAULT_TRIGGER_CHARS.to_vec(),
            debounce_suppressed: false,
            auto_trigger: true,
            keybindings: Keybindings::default(),
            theme: PopupTheme::default(),
            auto_themes: None,
            background: Background::default(),
            generator_timeout_ms: DEFAULT_GENERATOR_TIMEOUT_MS,
            dynamic_rx: None,
            dynamic_task: None,
            dynamic_notify: Arc::new(Notify::new()),
            feedback_tick_notify: Arc::new(Notify::new()),
            feedback: AsyncFeedback::Idle,
            feedback_dismiss_ms: 1200,
            pending_failed: Vec::new(),
            pending_empty_count: 0,
            dynamic_ctx: None,
            dynamic_cwd: None,
            terminal_profile,
            overlay_scroll_deficit: 0,
            last_trigger_fingerprint: None,
            buffer_generation: 0,
            spawned_generation: 0,
            render_block_ms: 80,
            min_popup_width: DEFAULT_MIN_POPUP_WIDTH,
            max_popup_width: DEFAULT_MAX_POPUP_WIDTH,
            detail_box_mode: DescriptionBoxMode::Off,
            detail_box_max_width: 60,
            detail_box_lines: 5,
            detail_box_debounce_ms: 80,
            last_detail_layout: None,
            detail_redraw_notify: Arc::new(Notify::new()),
            detail_debounce: DetailDebounceState::default(),
            output_epoch: 0,
            overlay_render_generation: 0,
            pending_overlay_render: None,
            overlay_cleanup_generation: 0,
            pending_overlay_cleanup: None,
            tab_accepts_top: false,
            crashed_providers: Arc::default(),
            retired: false,
            wrap_navigation: false,
            previews: Previews::default(),
            commands: CommandRecorder::default(),
            suggest_cwd: PathBuf::from("."),
            word_accept_target: None,
            ghost: GhostText::default(),
        })
    }

    pub fn dynamic_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.dynamic_notify)
    }

    pub fn feedback_tick_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.feedback_tick_notify)
    }

    /// Spawn the cache-eviction sweep using the provided config. Returns
    /// `None` when eviction is disabled.
    pub fn spawn_spec_cache_sweep(
        &self,
        cfg: gc_config::SpecCacheConfig,
    ) -> Option<SpecCacheSweep> {
        self.engine.spawn_spec_cache_sweep(cfg)
    }

    pub fn with_popup_config(mut self, max_visible: usize) -> Self {
        self.max_visible = max_visible;
        self
    }

    pub fn with_feedback_dismiss_ms(mut self, ms: u16) -> Self {
        self.feedback_dismiss_ms = ms;
        self
    }

    /// Set the maximum time (ms) to block waiting for a high-priority async
    /// generator before painting sync-only results. 0 disables bounded
    /// blocking. Corresponds to `config.popup.render_block_ms`.
    pub fn with_render_block_ms(mut self, ms: u64) -> Self {
        self.render_block_ms = ms;
        self
    }

    /// Return the current render-block budget in milliseconds.
    pub fn render_block_ms(&self) -> u64 {
        self.render_block_ms
    }

    /// Whether the accept key accepts the top suggestion when nothing has been
    /// navigated. Observable for the config-reload propagation test.
    pub fn tab_accepts_top(&self) -> bool {
        self.tab_accepts_top
    }

    /// Enable/disable accepting the top suggestion on the accept key (Tab) when
    /// nothing has been navigated. Corresponds to `config.popup.tab_accepts_top`.
    pub fn with_tab_accepts_top(mut self, enabled: bool) -> Self {
        self.tab_accepts_top = enabled;
        self
    }

    /// Also applied on config reload.
    pub(crate) fn set_command_recorder(&mut self, recorder: CommandRecorder) {
        self.commands = recorder;
    }

    /// The shell reported a command.
    pub(crate) fn command_event(&mut self, event: CommandEvent) {
        if let Some(Recorded { record, is_first }) = self.commands.observe(event) {
            if is_first {
                self.engine.forget_learned();
            }
            self.engine.learn(&record);
        }
    }

    /// Also applied on config reload.
    pub(crate) fn configure_previews(&mut self, config: &gc_config::PopupConfig) {
        self.previews.configure(config);
    }

    /// Wrap from the last suggestion to the first and back. Corresponds to
    /// `config.popup.wrap_navigation`; also applied on config reload.
    pub fn set_wrap_navigation(&mut self, enabled: bool) {
        self.wrap_navigation = enabled;
    }

    /// Set popup min/max width bounds (display columns). Stored on the
    /// handler and read on every render; further clamping against the live
    /// `screen_cols` happens inside `compute_layout`.
    pub fn with_popup_widths(mut self, min_width: u16, max_width: u16) -> Self {
        self.min_popup_width = min_width;
        self.max_popup_width = max_width;
        self
    }

    /// Configure the adjacent description box. `mode` toggles the feature;
    /// `max_width`, `lines`, and `debounce_ms` are stored verbatim — callers
    /// must pass values already clamped at config load time by
    /// `gc_config::GhostConfig::normalize`.
    pub fn with_description_box(
        mut self,
        mode: DescriptionBoxMode,
        max_width: u16,
        lines: u16,
        debounce_ms: u16,
    ) -> Self {
        self.detail_box_mode = mode;
        self.detail_box_max_width = max_width;
        self.detail_box_lines = lines;
        self.detail_box_debounce_ms = debounce_ms as u64;
        self
    }

    /// Notify fired when the detail-box debounce window expires; the proxy
    /// listens and triggers a re-render.
    pub fn detail_redraw_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.detail_redraw_notify)
    }

    pub fn with_trigger_chars(mut self, chars: &[char]) -> Self {
        self.trigger_chars = chars.to_vec();
        self
    }

    pub fn with_auto_trigger(mut self, auto_trigger: bool) -> Self {
        self.auto_trigger = auto_trigger;
        self
    }

    pub fn with_keybindings(mut self, keybindings: Keybindings) -> Self {
        self.keybindings = keybindings;
        self
    }

    pub fn with_theme(mut self, theme: PopupTheme) -> Self {
        self.theme = theme;
        self
    }

    fn reset_detail_debounce_state(&mut self) {
        self.detail_debounce.reset();
    }

    fn replace_suggestions_and_reset_overlay(&mut self, suggestions: Vec<Suggestion>) {
        self.suggestions = suggestions;
        self.overlay.reset();
        self.reset_detail_debounce_state();
        self.reselect_word_accept_target();
    }

    fn reselect_word_accept_target(&mut self) {
        let Some(target) = &self.word_accept_target else {
            return;
        };
        if let Some(idx) = self.suggestions.iter().position(|s| &s.text == target) {
            self.overlay.selected = Some(idx);
            self.overlay.scroll_offset = (idx + 1).saturating_sub(self.max_visible.max(1));
        }
    }

    fn stage_overlay_cleanup(&mut self, scope: CleanupScope) {
        self.overlay_cleanup_generation = self.overlay_cleanup_generation.wrapping_add(1);
        self.pending_overlay_render = None;
        self.pending_overlay_cleanup = Some(PendingOverlayCleanup {
            token: OverlayCleanupToken(self.overlay_cleanup_generation),
            scope,
        });
    }

    /// Apply suggestion engine configuration during the builder phase.
    ///
    /// # Contract
    ///
    /// - **Must be called before the handler is shared.** Internally this
    ///   `try_unwrap`s the engine `Arc`, which only succeeds while the
    ///   refcount is exactly 1. Once the handler has been wrapped in
    ///   `Arc<Mutex<InputHandler>>` and handed off to the proxy tasks
    ///   (see `proxy.rs`), calling this method will panic with
    ///   `"with_suggest_config called after engine was shared"`.
    /// - **Builder phase only.** Call site convention is a single chained
    ///   `.with_suggest_config(...)` on the freshly constructed handler,
    ///   before any `handle_*` / `process_key` call.
    /// - **If never called**, the engine uses whatever defaults
    ///   `SuggestionEngine::new()` installs (all providers on,
    ///   `DEFAULT_MAX_RESULTS` for both main and history pools) and
    ///   `generator_timeout_ms` stays at [`DEFAULT_GENERATOR_TIMEOUT_MS`].
    /// - **Eager vs. lazy fields.** The provider / result-cap parameters are
    ///   baked into the engine at construction; `generator_timeout_ms` is
    ///   stored on the handler and read on every `spawn_generators` call.
    ///   None of them change thereafter without going through
    ///   [`InputHandler::update_config`] / a runtime reload path.
    /// - **Repeated calls** are supported in theory (each call consumes
    ///   `self` and rebuilds the engine) but the current call path in
    ///   `proxy.rs` only invokes it once, so treat it as idempotent-by-replacement.
    #[allow(clippy::too_many_arguments)]
    pub fn with_suggest_config(
        self,
        max_results: usize,
        commands: bool,
        max_history_results: usize,
        filesystem: bool,
        specs: bool,
        git: bool,
        js_runtime: bool,
        generator_timeout_ms: u64,
    ) -> Self {
        // During builder phase the Arc has exactly one reference, so try_unwrap succeeds.
        // Can't use .expect() directly because SuggestionEngine doesn't derive Debug;
        // unwrap_or_else with an explicit message gives the same cleaner diagnostic.
        let engine = Arc::try_unwrap(self.engine)
            .unwrap_or_else(|_| {
                panic!("internal invariant: engine Arc was captured by shared reference")
            })
            .with_suggest_config(
                max_results,
                commands,
                max_history_results,
                filesystem,
                specs,
                git,
                js_runtime,
            );
        Self {
            engine: Arc::new(engine),
            generator_timeout_ms,
            ..self
        }
    }

    pub fn with_aws_sdk_config(self, enabled: bool, fallback_to_cli: bool) -> Self {
        let engine = Arc::try_unwrap(self.engine)
            .unwrap_or_else(|_| {
                panic!("internal invariant: engine Arc was captured by shared reference")
            })
            .with_aws_sdk_config(enabled, fallback_to_cli);
        Self {
            engine: Arc::new(engine),
            ..self
        }
    }

    /// Offer zoxide's directories to `cd`. Builder-time only, like
    /// [`Self::with_suggest_config`].
    pub fn with_zoxide_cd(self, enabled: bool) -> Self {
        let engine = Arc::try_unwrap(self.engine)
            .unwrap_or_else(|_| {
                panic!("internal invariant: engine Arc was captured by shared reference")
            })
            .with_zoxide_cd(enabled);
        Self {
            engine: Arc::new(engine),
            ..self
        }
    }

    /// Whom to ask about commands without a spec. Builder-time only, like
    /// [`Self::with_suggest_config`].
    pub fn with_fallback(
        self,
        sources: gc_suggest::providers::command_completion::Sources,
    ) -> Self {
        let engine = Arc::try_unwrap(self.engine)
            .unwrap_or_else(|_| {
                panic!("internal invariant: engine Arc was captured by shared reference")
            })
            .with_fallback(sources);
        Self {
            engine: Arc::new(engine),
            ..self
        }
    }

    /// Weights of what was learned from the commands run. Builder-time only,
    /// like [`Self::with_suggest_config`].
    pub fn with_ranking(self, weights: gc_config::RankingConfig) -> Self {
        let engine = Arc::try_unwrap(self.engine)
            .unwrap_or_else(|_| {
                panic!("internal invariant: engine Arc was captured by shared reference")
            })
            .with_ranking(weights);
        Self {
            engine: Arc::new(engine),
            ..self
        }
    }

    /// Set the query match strategy (fuzzy subsequence vs contiguous
    /// substring) on the underlying engine. Builder-time only — must run
    /// before the engine `Arc` is shared, like [`Self::with_suggest_config`].
    pub fn with_match_mode(self, mode: gc_config::MatchMode) -> Self {
        let engine = Arc::try_unwrap(self.engine)
            .unwrap_or_else(|_| {
                panic!("internal invariant: engine Arc was captured by shared reference")
            })
            .with_match_mode(mode);
        Self {
            engine: Arc::new(engine),
            ..self
        }
    }

    /// Re-rank a merged candidate `pool` against the live typed `word`.
    ///
    /// Shared by the two async merge paths (the bounded-block first paint and
    /// `try_merge_dynamic`) so both honor the engine's [`MatchMode`] identically
    /// — keeping them in lockstep instead of duplicating the branch at each
    /// call site.
    ///
    /// An empty `word` keeps the FULL pool, what the user uses most first:
    /// truncating on an empty query would alphabetically evict high-value
    /// candidates from large dynamic pools, so a later non-empty re-rank can
    /// still recover late arrivals. A non-empty `word` filters and ranks under
    /// the engine's configured match mode, capped at `max_visible * 5`.
    fn rerank_live(
        &self,
        ctx: &CommandContext,
        cwd: &Path,
        pool: Vec<Suggestion>,
    ) -> Vec<Suggestion> {
        let max_results = if ctx.current_word.is_empty() {
            usize::MAX
        } else {
            self.max_visible * 5
        };
        self.engine
            .rank(&ctx.current_word, pool, max_results, ctx, cwd)
    }

    /// Follow the terminal's background with these themes, or stop following
    /// it and keep the current theme.
    pub(crate) fn set_auto_themes(&mut self, themes: Option<[PopupTheme; 2]>) {
        self.auto_themes = themes;
        self.set_background(self.background);
    }

    /// An open popup changes color the next time it is drawn.
    pub(crate) fn set_background(&mut self, background: Background) {
        self.background = background;
        if let Some([dark, light]) = &self.auto_themes {
            self.theme = match background {
                Background::Dark => dark.clone(),
                Background::Light => light.clone(),
            };
        }
    }

    pub(crate) fn follows_background(&self) -> bool {
        self.auto_themes.is_some()
    }

    #[cfg(test)]
    pub(crate) fn theme(&self) -> &PopupTheme {
        &self.theme
    }

    /// Update runtime-configurable fields without restarting the proxy.
    /// Called by the config file watcher when config.toml changes on disk.
    /// Returns cleanup bytes to write to stdout (e.g. popup clear on
    /// auto_trigger toggle, or detail-box clear when description_box is
    /// disabled at runtime).
    #[allow(clippy::too_many_arguments)]
    pub fn update_config(
        &mut self,
        theme: PopupTheme,
        keybindings: Keybindings,
        trigger_chars: &[char],
        max_visible: usize,
        feedback_dismiss_ms: u16,
        auto_trigger: bool,
        min_popup_width: u16,
        max_popup_width: u16,
        detail_box_mode: DescriptionBoxMode,
        detail_box_max_width: u16,
        detail_box_lines: u16,
        detail_box_debounce_ms: u16,
        render_block_ms: u64,
        tab_accepts_top: bool,
    ) -> Vec<u8> {
        let mut cleanup = Vec::new();
        let mut cleanup_scope: Option<CleanupScope> = None;
        let mut detail_cleanup_staged = false;

        // If auto_trigger is being disabled, tear down all pending state —
        // not just the visible popup.  A pending trigger_requested or in-flight
        // dynamic_task can survive without the popup being visible (e.g. the
        // debounce timer set trigger_requested but trigger() hasn't fired yet).
        if self.auto_trigger && !auto_trigger {
            if self.visible {
                if let Some(layout) = self.last_layout.clone() {
                    self.bump_output_epoch();
                    // TODO(phase-N-follow-up): route through
                    // with_overlay_update_frame so the popup-clear and the
                    // subsequent detail-clear land inside ONE balanced DECSET
                    // 2026 pair on Synchronized terminals (see PR #138 "Out
                    // of scope" — render_at was scoped to do this; the
                    // config-cleanup path was deliberately deferred).
                    clear_popup(&mut cleanup, &layout, &self.terminal_profile);
                    if let Some(ref det) = self.last_detail_layout {
                        clear_detail_box(&mut cleanup, det);
                        detail_cleanup_staged = true;
                    }
                    cleanup_scope = Some(CleanupScope::MainAndDetail);
                } else if let Some(det) = self.last_detail_layout.clone() {
                    self.bump_output_epoch();
                    clear_detail_box(&mut cleanup, &det);
                    cleanup_scope = Some(CleanupScope::MainAndDetail);
                    detail_cleanup_staged = true;
                }
                self.visible = false;
                self.suggestions.clear();
                self.overlay.reset();
                self.reset_detail_debounce_state();
            }
            if let Some(handle) = self.dynamic_task.take() {
                handle.abort();
            }
            self.dynamic_rx = None;
            self.dynamic_ctx = None;
            self.feedback = AsyncFeedback::Idle;
            self.pending_failed.clear();
            self.pending_empty_count = 0;
            self.trigger_requested = false;
        }

        self.theme = theme;
        self.keybindings = keybindings;
        self.trigger_chars = trigger_chars.to_vec();
        self.max_visible = max_visible;
        self.feedback_dismiss_ms = feedback_dismiss_ms;
        self.auto_trigger = auto_trigger;
        self.min_popup_width = min_popup_width;
        self.max_popup_width = max_popup_width;
        if self.detail_box_mode != DescriptionBoxMode::Off
            && detail_box_mode == DescriptionBoxMode::Off
        {
            if !detail_cleanup_staged {
                if let Some(det) = self.last_detail_layout.clone() {
                    self.bump_output_epoch();
                    clear_detail_box(&mut cleanup, &det);
                    cleanup_scope.get_or_insert(CleanupScope::DetailOnly);
                }
            }
            self.reset_detail_debounce_state();
        }
        if let Some(scope) = cleanup_scope {
            self.stage_overlay_cleanup(scope);
        }
        self.detail_box_mode = detail_box_mode;
        self.detail_box_max_width = detail_box_max_width;
        self.detail_box_lines = detail_box_lines;
        self.detail_box_debounce_ms = detail_box_debounce_ms as u64;
        self.render_block_ms = render_block_ms;
        self.tab_accepts_top = tab_accepts_top;

        cleanup
    }

    pub fn has_pending_trigger(&self) -> bool {
        self.trigger_requested
    }

    pub fn clear_trigger_request(&mut self) {
        self.trigger_requested = false;
    }

    pub fn is_debounce_suppressed(&self) -> bool {
        self.debounce_suppressed
    }

    pub fn auto_trigger_enabled(&self) -> bool {
        self.auto_trigger
    }

    // The #[doc(hidden)] pub accessors below exist solely so integration tests
    // can simulate generator drift / drive the rx channel directly. They are
    // not part of the supported API.

    /// Restore a channel receiver that was taken out for an awaited bounded-block
    /// window but was not consumed (e.g. due to keystroke cancellation). This
    /// allows `dynamic_merge_loop` to pick up the result when the generator
    /// eventually completes.
    #[doc(hidden)]
    pub fn restore_dynamic_rx(&mut self, rx: mpsc::Receiver<DynamicResult>) {
        self.dynamic_rx = Some(rx);
    }

    /// Returns whether the `dynamic_rx` channel is set (a generator is pending).
    #[doc(hidden)]
    pub fn has_dynamic_rx(&self) -> bool {
        self.dynamic_rx.is_some()
    }

    /// Returns whether `dynamic_task` is set (a generator task handle is owned).
    #[doc(hidden)]
    pub fn has_dynamic_task(&self) -> bool {
        self.dynamic_task.is_some()
    }

    /// Takes the `dynamic_rx` channel out of the handler, leaving `None`.
    #[doc(hidden)]
    pub fn take_dynamic_rx(&mut self) -> Option<mpsc::Receiver<DynamicResult>> {
        self.dynamic_rx.take()
    }

    #[doc(hidden)]
    pub fn feedback_kind(&self) -> &AsyncFeedback {
        &self.feedback
    }

    #[doc(hidden)]
    pub fn output_epoch(&self) -> u64 {
        self.output_epoch
    }

    pub(crate) fn overlay_write_ticket(&self) -> OverlayWriteTicket {
        OverlayWriteTicket {
            epoch: self.output_epoch,
            render_token: self
                .pending_overlay_render
                .as_ref()
                .map(|pending| pending.token),
            cleanup_token: self
                .pending_overlay_cleanup
                .as_ref()
                .map(|pending| pending.token),
        }
    }

    pub(crate) fn commit_overlay_write(&mut self, ticket: OverlayWriteTicket) {
        if let Some(token) = ticket.render_token {
            if let Some(pending) = self
                .pending_overlay_render
                .take_if(|pending| pending.token == token)
            {
                self.overlay_scroll_deficit = pending.layout.scroll_deficit;
                self.last_layout = Some(pending.layout);
                self.last_detail_layout = pending.detail_layout;
            }
        }

        if let Some(token) = ticket.cleanup_token {
            if let Some(pending) = self
                .pending_overlay_cleanup
                .take_if(|pending| pending.token == token)
            {
                if matches!(pending.scope, CleanupScope::MainAndDetail) {
                    self.last_layout = None;
                }
                self.last_detail_layout = None;
            }
        }
        self.publish_overlay_areas();
    }

    /// Tell the panic hook what to clear off the screen.
    fn publish_overlay_areas(&self) {
        let popup = self.last_layout.as_ref().map(OverlayRect::from_popup);
        let detail = self.last_detail_layout.as_ref();
        let ghost_text = self.ghost.area.map(|area| crash::Area {
            row: area.row.saturating_sub(self.overlay_scroll_deficit),
            ..area
        });
        crash::set_overlay_areas([
            popup.map(OverlayRect::crash_area),
            detail
                .map(OverlayRect::from_detail)
                .map(OverlayRect::crash_area),
            ghost_text,
        ]);
    }

    /// Drop all popup state without drawing, for good. The caller clears the
    /// screen.
    pub(crate) fn retire(&mut self) {
        self.retired = true;
        self.abort_dynamic_task_and_clear_ctx();
        self.visible = false;
        self.suggestions.clear();
        self.last_layout = None;
        self.last_detail_layout = None;
        self.pending_overlay_render = None;
        self.pending_overlay_cleanup = None;
        // Renders still waiting to be written are now stale.
        self.bump_output_epoch();
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }

    pub(crate) fn is_retired(&self) -> bool {
        self.retired
    }

    #[cfg(test)]
    pub(crate) fn has_overlay_ownership(&self) -> bool {
        self.visible || self.last_layout.is_some() || !matches!(self.feedback, AsyncFeedback::Idle)
    }

    pub(crate) fn discard_overlay_ownership_after_stale_write(
        &mut self,
        ticket: OverlayWriteTicket,
    ) {
        self.ghost.drawn = None;
        // The user may not have seen it.
        self.ghost.offer = None;
        if let Some(token) = ticket.cleanup_token {
            if self
                .pending_overlay_cleanup
                .take_if(|pending| pending.token == token)
                .is_some()
            {
                return;
            }
        }

        let Some(token) = ticket.render_token else {
            return;
        };
        let Some(pending) = self.pending_overlay_render.as_ref() else {
            return;
        };
        if pending.token != token {
            return;
        }

        self.pending_overlay_render = None;
        self.visible = false;
        self.suggestions.clear();
        self.overlay.reset();
        self.last_layout = None;
        self.last_detail_layout = None;
        self.reset_detail_debounce_state();
        self.debounce_suppressed = false;
        if let Some(handle) = self.dynamic_task.take() {
            handle.abort();
        }
        self.dynamic_rx = None;
        self.dynamic_ctx = None;
        self.feedback = AsyncFeedback::Idle;
        self.pending_failed.clear();
        self.pending_empty_count = 0;
        self.last_trigger_fingerprint = None;
        self.bump_output_epoch();
        self.publish_overlay_areas();
    }

    /// Returns the current suggestions slice (read-only).
    #[doc(hidden)]
    pub fn current_suggestions(&self) -> &[Suggestion] {
        &self.suggestions
    }

    /// Set the `spawned_generation` field, simulating a `spawn_generators` run
    /// for the current `buffer_generation`.
    #[doc(hidden)]
    pub fn set_spawned_generation(&mut self, gen: u64) {
        self.spawned_generation = gen;
    }

    #[doc(hidden)]
    pub fn set_buffer_generation(&mut self, gen: u64) {
        self.buffer_generation = gen;
    }

    #[doc(hidden)]
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    #[cfg(test)]
    pub(crate) fn test_with_engine(mut self, engine: SuggestionEngine) -> Self {
        self.engine = Arc::new(engine);
        self
    }

    #[cfg(test)]
    pub(crate) fn test_with_visible_suggestions(
        mut self,
        suggestions: Vec<Suggestion>,
        selected: usize,
    ) -> Self {
        self.suggestions = suggestions;
        self.visible = true;
        self.overlay.selected = Some(selected);
        self.last_layout = Some(PopupLayout {
            start_row: 5,
            start_col: 0,
            width: 20,
            height: 1,
            scroll_deficit: 0,
        });
        self
    }

    #[cfg(test)]
    pub(crate) fn displayed_detail_idx_for_test(&self) -> Option<usize> {
        self.detail_debounce.displayed_idx
    }

    #[cfg(test)]
    pub(crate) fn detail_debounce_pending_for_test(&self) -> bool {
        self.detail_debounce.pending
    }

    #[cfg(test)]
    pub(crate) fn set_detail_debounce_pending_for_test(&mut self, pending: bool) {
        self.detail_debounce.pending = pending;
    }

    /// Prime `dynamic_ctx` to the "no context" state that matches an empty
    /// buffer, bypassing `spawn_generators`.
    #[doc(hidden)]
    pub fn prime_dynamic_ctx_for_empty_buffer(&mut self) {
        let base_ctx = gc_buffer::parse_command_context("", 0);
        self.dynamic_ctx = Some(DynamicCtxSnapshot::capture(&base_ctx, false));
    }

    /// Prime `dynamic_ctx` from an arbitrary buffer + cursor so tests can
    /// drive the staleness check against a non-empty live buffer.
    #[doc(hidden)]
    pub fn prime_dynamic_ctx_for_buffer(&mut self, buffer: &str, cursor: usize) {
        let base_ctx = gc_buffer::parse_command_context(buffer, cursor);
        self.dynamic_ctx = Some(DynamicCtxSnapshot::capture(&base_ctx, false));
    }

    /// Seed `dynamic_task` with a no-op spawn handle so tests can verify
    /// abort/clear semantics without spinning up a real generator.
    #[doc(hidden)]
    pub fn seed_dynamic_task_noop(&mut self) {
        self.dynamic_task = Some(tokio::spawn(async {}));
    }

    /// Read the last trigger fingerprint so tests can assert `apply_block_result`
    /// stamped it on success / left it untouched on stale.
    /// `config.popup.ghost_text`; also applied on config reload.
    pub fn set_ghost_text(&mut self, mode: GhostTextMode) {
        self.ghost.mode = mode;
        self.ghost.popup_wanted = false;
    }

    /// The shell reported the line anew.
    pub(crate) fn line_reported(&mut self) {
        self.ghost.awaits_report = false;
    }

    /// The output that [`Self::handle_terminal_output`] was called for is on
    /// the screen.
    pub(crate) fn output_written(
        &mut self,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut dyn Write,
    ) {
        match parser.lock() {
            Ok(mut p) => p.state_mut().output_written(),
            Err(e) => {
                tracing::warn!("parser mutex poisoned in output_written: {e}");
                return;
            }
        }
        self.update_ghost_text(parser, stdout);
    }

    /// Show what the line most likely becomes, after the cursor. Writes
    /// nothing if that is on the screen already.
    pub(crate) fn update_ghost_text(
        &mut self,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut dyn Write,
    ) {
        // Before the shell reports what a key did, the line is out of date: it
        // may have started the command.
        if self.ghost.is_idle() || self.ghost.awaits_report || self.retired {
            return;
        }
        let (line, cwd, free_cells, cursor) = match parser.lock() {
            Ok(p) => {
                let state = p.state();
                if state.command_buffer().is_none_or(str::is_empty) {
                    self.ghost.popup_wanted = false;
                    self.ghost.from_history = None;
                }
                if state.buffer_pending_display() || !state.can_draw_at_cursor() {
                    // What is there goes with the output that is due.
                    return;
                }
                (
                    typed_line(state).map(str::to_owned),
                    state.cwd().cloned().unwrap_or_else(|| PathBuf::from(".")),
                    state.free_cells_after_cursor(),
                    state.cursor_position(),
                )
            }
            Err(e) => {
                tracing::warn!("parser mutex poisoned in update_ghost_text: {e}");
                return;
            }
        };
        // What the text itself covers is free too: the parser doesn't see it.
        let offer = line.and_then(|line| {
            let rest = self.rest_of_line(&line, &cwd)?;
            let (shown, width) = gc_overlay::fit_ghost_text(&rest, free_cells)?;
            Some((line, rest, shown, width))
        });
        let (offer, shown, width) = match offer {
            Some((line, rest, shown, width)) => (Some((line, rest)), shown, width),
            None => (None, String::new(), 0),
        };
        self.ghost.offer = offer;
        if self.ghost.drawn.as_ref() == Some(&shown) || (width == 0 && self.ghost.width() == 0) {
            return;
        }
        let old_width = self.ghost.width();
        let mut buf = Vec::new();
        gc_overlay::with_overlay_update_frame(&mut buf, &self.terminal_profile, |buf| {
            gc_overlay::draw_ghost_text(buf, &shown, width, &self.theme.ghost_text_on, old_width);
        });
        let _ = stdout.write_all(&buf);
        // This may never get written (see `write_overlay_if_current`), so
        // remember all that can be on the screen until the shell's next
        // output, which erases it in any case.
        self.ghost.drawn = Some(shown);
        self.ghost.area = Some(crash::Area {
            row: cursor.0,
            col: cursor.1,
            width: width.max(old_width),
            height: 1,
        });
        self.publish_overlay_areas();
    }

    /// What follows `line`: the suggestion the user selected, else the command
    /// of the history that fits best, else the suggestion at the top.
    fn rest_of_line(&mut self, line: &str, cwd: &Path) -> Option<String> {
        if self.ghost.mode == GhostTextMode::Off || self.debounce_suppressed {
            return None;
        }
        if let Some(selected) = self.overlay.selected.filter(|_| self.visible) {
            return continuation(self.suggestions.get(selected)?, line);
        }
        let known = (self.ghost.from_history.take()).filter(|(known, _)| known == line);
        let (_, rest) = self.ghost.from_history.insert(
            known.unwrap_or_else(|| (line.to_owned(), self.engine.continue_line(line, cwd))),
        );
        if let Some(rest) = rest {
            return Some(rest.clone());
        }
        if self.visible {
            return continuation(self.suggestions.first()?, line);
        }
        let only_match = self.ghost.only_match.as_ref();
        let (_, rest) = only_match.filter(|(typed, _)| typed == line)?;
        Some(rest.clone())
    }

    /// Erase the ghost text. The cursor has to be where it was then.
    fn erase_ghost_text(&mut self, stdout: &mut dyn Write) {
        self.ghost.offer = None;
        self.ghost.drawn = None;
        if self.ghost.width() > 0 {
            let mut buf = Vec::new();
            gc_overlay::draw_ghost_text(&mut buf, "", 0, b"", self.ghost.width());
            let _ = stdout.write_all(&buf);
            self.ghost.area = None;
            self.publish_overlay_areas();
        }
    }

    /// Whether the popup stays closed until the user asks for it.
    fn shows_only_ghost_text(&self) -> bool {
        self.ghost.mode == GhostTextMode::Only && !self.visible && !self.ghost.popup_wanted
    }

    /// In place of opening the popup, see if the word can only become one
    /// thing.
    fn find_only_match(&mut self, parser: &Arc<Mutex<TerminalParser>>) {
        let (line, cwd, env) = match parser.lock() {
            Ok(p) => {
                let state = p.state();
                let Some(line) = typed_line(state) else {
                    return;
                };
                let cwd = state.cwd().cloned().unwrap_or_else(|| PathBuf::from("."));
                (line.to_owned(), cwd, state.shell_env().cloned())
            }
            Err(e) => {
                tracing::warn!("parser mutex poisoned in find_only_match: {e}");
                return;
            }
        };
        let ctx = parse_command_context(&line, line.chars().count());
        if ctx.current_word.is_empty() {
            return;
        }
        let found = self
            .engine
            .suggest_sync_with_env(&ctx, &cwd, &line, env.as_ref());
        let suggestions = found.map(|found| found.suggestions).unwrap_or_default();
        let mut rests = suggestions
            .iter()
            .filter(|s| s.kind != gc_suggest::SuggestionKind::History)
            .filter(|s| s.text.starts_with(&ctx.current_word))
            .map(|s| continuation(s, &line));
        let only = rests.next().filter(|_| rests.next().is_none()).flatten();
        self.ghost.only_match = only.map(|rest| (line, rest));
    }

    /// The bytes that insert the ghost text, or the next word of it, if `key`
    /// does that.
    fn accept_ghost_text(
        &mut self,
        key: &KeyEvent,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut dyn Write,
    ) -> Option<Vec<u8>> {
        let is_whole = self.keybindings.accept_ghost_text.matches(key);
        let has_selection = self.visible && self.overlay.selected.is_some();
        // `accept_word` of the popup does it for a selected suggestion.
        if !is_whole && (has_selection || !self.keybindings.accept_word.matches(key)) {
            return None;
        }
        let rest = match parser.lock() {
            Ok(p) => self.ghost.acceptable(p.state())?.to_owned(),
            Err(e) => {
                tracing::warn!("parser mutex poisoned in accept_ghost_text: {e}");
                return None;
            }
        };
        if has_selection {
            return Some(self.accept_with_chaining(parser, stdout));
        }
        if self.visible {
            self.close_for_partial_insert(stdout);
        }
        let end = if is_whole {
            rest.len()
        } else {
            next_word_len(&rest)
        };
        Some(rest.as_bytes()[..end].to_vec())
    }

    #[doc(hidden)]
    pub fn last_trigger_fingerprint(&self) -> Option<TriggerFingerprint> {
        self.last_trigger_fingerprint
    }

    /// Process a single key event. Returns the raw bytes to forward to the PTY,
    /// or empty if the key was intercepted by the popup.
    pub fn process_key(
        &mut self,
        key: &KeyEvent,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut dyn Write,
    ) -> Vec<u8> {
        self.word_accept_target = None;
        let forward = if let Some(bytes) = self.accept_ghost_text(key, parser, stdout) {
            bytes
        } else if self.visible {
            self.process_key_visible(key, parser, stdout)
        } else {
            self.process_key_hidden(key, parser, stdout)
        };
        if forward.is_empty() {
            self.update_ghost_text(parser, stdout);
        } else {
            self.ghost.awaits_report = true;
        }
        forward
    }

    fn process_key_visible(
        &mut self,
        key: &KeyEvent,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut dyn Write,
    ) -> Vec<u8> {
        crash::test_panic("popup-key");
        let visible_rows = self.effective_navigation_visible_rows(parser);

        // Bindings compare logical keys (see `KeySet::matches`). Forwarding
        // below still uses `key`, preserving the encoding the terminal sent.
        // The order is documented on `KeybindingsConfig::actions`.
        if self.keybindings.navigate_up.matches(key) {
            if self.wrap_navigation {
                self.overlay
                    .move_up_wrapping(self.suggestions.len(), visible_rows);
            } else {
                self.overlay.move_up();
            }
            self.render(parser, stdout);
            return Vec::new();
        }
        if self.keybindings.navigate_down.matches(key) {
            if self.wrap_navigation {
                self.overlay
                    .move_down_wrapping(self.suggestions.len(), visible_rows);
            } else {
                self.overlay.move_down(self.suggestions.len(), visible_rows);
            }
            self.render(parser, stdout);
            return Vec::new();
        }
        if self.keybindings.accept.matches(key) {
            if self.effective_selected().is_none() {
                self.dismiss(stdout);
                return key_to_bytes(key);
            }
            return self.accept_with_chaining(parser, stdout);
        }
        if self.keybindings.accept_and_enter.matches(key) {
            let selected = self.overlay.selected.and_then(|i| self.suggestions.get(i));
            if selected.is_some_and(|s| !s.may_run_on_accept()) {
                return self.accept_with_chaining(parser, stdout);
            }
            if self.overlay.selected.is_some() {
                let mut forward = self.accept_suggestion(parser);
                self.dismiss(stdout);
                forward.push(0x0D);
                return forward;
            } else {
                self.dismiss(stdout);
                return vec![0x0D];
            }
        }
        if self.keybindings.dismiss.matches(key) {
            self.dismiss(stdout);
            return Vec::new();
        }
        if self.keybindings.accept_common_prefix.matches(key) {
            return self.accept_common_prefix(key, parser, stdout);
        }
        if self.keybindings.accept_word.matches(key) {
            return self.accept_word(key, parser, stdout);
        }
        if self.keybindings.toggle_detail.matches(key) {
            // Lasts until the next toggle or config reload.
            self.detail_box_mode = match self.detail_box_mode {
                DescriptionBoxMode::Off => DescriptionBoxMode::Side,
                DescriptionBoxMode::Side => DescriptionBoxMode::Off,
            };
            self.reset_detail_debounce_state();
            self.render(parser, stdout);
            return Vec::new();
        }
        if self.keybindings.page_up.matches(key) {
            self.overlay.move_page_up(visible_rows);
            self.render(parser, stdout);
            return Vec::new();
        }
        if self.keybindings.page_down.matches(key) {
            self.overlay
                .move_page_down(self.suggestions.len(), visible_rows);
            self.render(parser, stdout);
            return Vec::new();
        }
        if self.keybindings.first.matches(key) {
            self.overlay.move_home(self.suggestions.len());
            self.render(parser, stdout);
            return Vec::new();
        }
        if self.keybindings.last.matches(key) {
            self.overlay.move_end(self.suggestions.len(), visible_rows);
            self.render(parser, stdout);
            return Vec::new();
        }

        // Remaining structural keys/default visible-popup handling.
        match key {
            KeyEvent::ArrowLeft
            | KeyEvent::ArrowRight
            | KeyEvent::ArrowLeftSs3
            | KeyEvent::ArrowRightSs3 => {
                self.dismiss(stdout);
                key_to_bytes(key)
            }
            KeyEvent::Printable(_) | KeyEvent::Backspace => {
                let forward = key_to_bytes(key);
                self.teardown_popup(stdout, true);
                // Defer re-trigger to Task B after shell updates buffer
                self.trigger_requested = true;
                forward
            }
            _ => {
                self.dismiss(stdout);
                key_to_bytes(key)
            }
        }
    }

    fn effective_navigation_visible_rows(&self, parser: &Arc<Mutex<TerminalParser>>) -> usize {
        let border_pad: u16 = if self.theme.borders { 2 } else { 0 };
        let min_screen = 1 + border_pad;

        let screen_rows = match parser.lock() {
            Ok(p) => p.state().screen_dimensions().0,
            Err(e) => {
                tracing::warn!(
                    "parser mutex poisoned while computing popup navigation height: {e} — \
                     using configured max_visible"
                );
                return self.max_visible.max(1);
            }
        };

        if screen_rows > min_screen {
            self.max_visible
                .min((screen_rows - 1 - border_pad) as usize)
                .max(1)
        } else {
            self.max_visible.max(1)
        }
    }

    /// The suggestion index the accept path should act on.
    ///
    /// Normally this is the navigated selection (`overlay.selected`). When
    /// `tab_accepts_top` is enabled and the user has not navigated yet, it
    /// falls back to the top item (index 0) so the accept key accepts the
    /// top-ranked suggestion directly (issue #150).
    ///
    /// Returns `None` when there is genuinely nothing to accept: no navigation
    /// and either the flag is off or the list is empty (e.g. a feedback-only
    /// popup). The fallback is gated on a non-empty list so a `Some(0)` index
    /// always points at a real suggestion.
    fn effective_selected(&self) -> Option<usize> {
        self.overlay
            .selected
            .or_else(|| (self.tab_accepts_top && !self.suggestions.is_empty()).then_some(0))
    }

    /// Accept the current suggestion, with directory chaining for paths ending in '/'.
    fn accept_with_chaining(
        &mut self,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut dyn Write,
    ) -> Vec<u8> {
        let selected_idx = match self.effective_selected() {
            Some(idx) if idx < self.suggestions.len() => idx,
            _ => {
                self.dismiss(stdout);
                return Vec::new();
            }
        };

        let selected_text = self.suggestions[selected_idx].text.clone();
        let selected_kind = self.suggestions[selected_idx].kind;
        let has_insert_value = self.suggestions[selected_idx].insert_value.is_some();
        let is_dir = selected_text.ends_with('/') && !has_insert_value;

        // Single parser lock for both the accept computation AND the
        // CD-chaining prediction. Prevents TOCTOU between the two reads and
        // mirrors the lock-ordering discipline established in proxy.rs.
        //
        // Poison handling mirrors render/accept_suggestion: if the parser
        // mutex is poisoned we can't read the buffer, so dismiss the popup
        // and return empty bytes. Failing here must not crash the proxy.
        let mut p = match parser.lock() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    "parser mutex poisoned in accept_with_chaining: {e} — \
                     dropping accept"
                );
                self.dismiss(stdout);
                return Vec::new();
            }
        };

        let AcceptLocked {
            forward,
            cwd,
            cursor,
            screen,
            escaped_replacement,
        } = match self.accept_suggestion_locked(&p) {
            Some(accepted) => accepted,
            None => {
                drop(p);
                self.dismiss(stdout);
                return Vec::new();
            }
        };

        // History entries never chain — they're full commands, not directory paths.
        if selected_kind == gc_suggest::SuggestionKind::History {
            drop(p);
            self.dismiss(stdout);
            return forward;
        }

        if !is_dir {
            drop(p);
            self.dismiss(stdout);
            // Append trailing space so the user can immediately type the next
            // argument. Skip for text ending in '=' (flag expecting value like
            // --output=) since the user needs to type the value directly, and
            // for insert values, which say themselves what follows.
            if escaped_replacement.ends_with(['=', ':']) && has_insert_value {
                // Complete the value once the shell reports the new line.
                self.trigger_requested = self.auto_trigger;
            }
            if !has_insert_value && !selected_text.ends_with('=') {
                return [forward, vec![b' ']].concat();
            }
            return forward;
        }

        // CD chaining: predict the buffer after acceptance and immediately
        // show next-level suggestions. Avoids timing issues with the shell's
        // OSC 7770 roundtrip. Reuses the already-held parser lock for the
        // prediction read and the `predict_command_buffer` mutation.
        let state = p.state();
        let buffer = state.command_buffer().unwrap_or("").to_string();
        let char_cursor = state.buffer_cursor(); // character offset
        let byte_cursor = char_to_byte_offset(&buffer, char_cursor);
        // Use the RAW on-screen word start, not `byte_cursor -
        // old_ctx.current_word.len()`: the tokenizer-decoded `current_word`
        // strips backslashes/quotes, so on a double-chain into a
        // space-containing dir (buffer already `cd My\ Folder/`) the decoded
        // length is shorter than the on-screen span and would mis-slice the
        // predicted buffer, leaving a stray fragment of the previous word.
        let raw_word_start = current_word_raw_start(&buffer, byte_cursor);
        // Mirror the accept path: in a quoted context the opening quote is
        // structural and `escaped_replacement` is bare text that relies on it
        // surviving. Slice the predicted buffer so the opening quote is kept
        // (delete starts after it), otherwise the predicted buffer drifts from
        // the bytes the shell actually receives.
        let old_quote = parse_command_context(&buffer, char_cursor).quote_state;
        let word_start_bytes =
            current_word_delete_start(&buffer, raw_word_start, byte_cursor, old_quote);

        // The shell receives `escaped_replacement` from `forward`; the
        // predicted buffer must use the same text so the next suggestion
        // round sees the bytes the shell will see, not the raw display text.
        let mut predicted = String::with_capacity(buffer.len() + escaped_replacement.len());
        predicted.push_str(&buffer[..word_start_bytes]);
        predicted.push_str(&escaped_replacement);
        if byte_cursor < buffer.len() {
            predicted.push_str(&buffer[byte_cursor..]);
        }
        // new_cursor is a char offset for predict_command_buffer
        let word_start_chars = byte_to_char_offset(&buffer, word_start_bytes);
        let new_cursor = word_start_chars + escaped_replacement.chars().count();

        let predicted_ctx = parse_command_context(&predicted, new_cursor);
        let predicted_buffer = predicted.clone();

        // Update parser with predicted buffer so subsequent accept computes
        // correct current_word.
        p.state_mut().predict_command_buffer(predicted, new_cursor);
        drop(p);

        let (cr, cc) = (cursor.row, cursor.col);
        let (sr, sc) = (screen.rows, screen.cols);

        match self
            .engine
            .suggest_sync(&predicted_ctx, &cwd, &predicted_buffer)
        {
            Ok(result) if !result.suggestions.is_empty() => {
                self.replace_suggestions_and_reset_overlay(result.suggestions);
                self.visible = true;
                self.render_at(stdout, cr, cc, sr, sc);
            }
            _ => {
                self.dismiss(stdout);
            }
        }

        forward
    }

    /// Insert the longest prefix shared by the suggestions that start with the
    /// typed word. The key is swallowed when that adds nothing, like a
    /// completion key at an ambiguous prefix.
    fn accept_common_prefix(
        &mut self,
        key: &KeyEvent,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut dyn Write,
    ) -> Vec<u8> {
        if self.suggestions.is_empty() {
            self.dismiss(stdout);
            return key_to_bytes(key);
        }
        let insertion = match parser.lock() {
            Ok(p) => common_prefix_insertion(&self.suggestions, p.state()),
            Err(e) => {
                tracing::warn!("parser mutex poisoned in accept_common_prefix: {e}");
                None
            }
        };
        match insertion {
            Some(bytes) => {
                self.close_for_partial_insert(stdout);
                bytes
            }
            None => Vec::new(),
        }
    }

    /// Insert the next word of the selected suggestion, or of the top one when
    /// nothing is selected. Once the whole suggestion is typed, accept it.
    fn accept_word(
        &mut self,
        key: &KeyEvent,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut dyn Write,
    ) -> Vec<u8> {
        let idx = self.overlay.selected.unwrap_or(0);
        let Some(suggestion) = self.suggestions.get(idx) else {
            self.dismiss(stdout);
            return key_to_bytes(key);
        };
        let insertion = match parser.lock() {
            Ok(p) => next_word_insertion(suggestion, p.state()),
            Err(e) => {
                tracing::warn!("parser mutex poisoned in accept_word: {e}");
                return Vec::new();
            }
        };
        match insertion {
            Some(bytes) if bytes.is_empty() => bytes,
            Some(bytes) => {
                let target = self.overlay.selected.map(|_| suggestion.text.clone());
                self.close_for_partial_insert(stdout);
                self.word_accept_target = target;
                bytes
            }
            None => {
                self.overlay.selected = Some(idx);
                self.accept_with_chaining(parser, stdout)
            }
        }
    }

    /// Close the popup and reopen it once the shell has the inserted text, as
    /// for a typed character.
    fn close_for_partial_insert(&mut self, stdout: &mut dyn Write) {
        self.teardown_popup(stdout, true);
        self.trigger_requested = true;
    }

    fn process_key_hidden(
        &mut self,
        key: &KeyEvent,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut dyn Write,
    ) -> Vec<u8> {
        if self.keybindings.trigger.matches(key) {
            // Manual trigger — fire immediately (no PTY roundtrip needed)
            self.debounce_suppressed = false;
            self.ghost.popup_wanted = true;
            self.trigger(parser, stdout);
            return Vec::new();
        }
        match key {
            KeyEvent::Printable(c) => {
                self.debounce_suppressed = false;
                let mut buf = [0u8; 4];
                let forward = c.encode_utf8(&mut buf).as_bytes().to_vec();
                if self.auto_trigger && self.trigger_chars.contains(c) {
                    // Defer trigger to Task B after shell processes the keystroke
                    self.trigger_requested = true;
                }
                forward
            }
            KeyEvent::ArrowUp
            | KeyEvent::ArrowDown
            | KeyEvent::ArrowUpSs3
            | KeyEvent::ArrowDownSs3 => {
                // History navigation — suppress debounce so the popup doesn't
                // trigger on buffer changes from shell history recall.
                self.debounce_suppressed = true;
                key_to_bytes(key)
            }
            _ => key_to_bytes(key),
        }
    }

    pub fn trigger(&mut self, parser: &Arc<Mutex<TerminalParser>>, stdout: &mut dyn Write) {
        if self.shows_only_ghost_text() {
            self.find_only_match(parser);
            return;
        }
        // Poison handling mirrors render/accept_suggestion: trigger() is the
        // main entry point of the suggestion pipeline (debounce loop, Task B
        // buffer_dirty/cwd_dirty, SIGWINCH). If the parser mutex is poisoned
        // we can't read the buffer or cursor, so log and bail out — the next
        // PTY input drives a retry. Propagating the poison here would crash
        // the proxy.
        let (buffer, cursor, cwd, shell_env, cursor_row, cursor_col, screen_rows, screen_cols) =
            match parser.lock() {
                Ok(mut p) => {
                    // CPR sync means the parser's cursor_row now reflects reality,
                    // so any accumulated scroll deficit from prior renders is stale.
                    if p.state_mut().take_cpr_synced() {
                        self.overlay_scroll_deficit = 0;
                    }
                    let state = p.state();
                    let buffer = state.command_buffer().unwrap_or("").to_string();
                    let cursor = state.buffer_cursor();
                    let cwd = state.cwd().cloned().unwrap_or_else(|| PathBuf::from("."));
                    let shell_env = state.shell_env().cloned();
                    let (cursor_row, cursor_col) = state.cursor_position();
                    let (screen_rows, screen_cols) = state.screen_dimensions();
                    (
                        buffer,
                        cursor,
                        cwd,
                        shell_env,
                        cursor_row,
                        cursor_col,
                        screen_rows,
                        screen_cols,
                    )
                }
                Err(e) => {
                    tracing::warn!("parser mutex poisoned in trigger: {e} — skipping trigger");
                    return;
                }
            };

        if buffer.is_empty() {
            if self.visible {
                self.dismiss(stdout);
            }
            return;
        }

        // Idempotency guard: if the buffer + cursor are unchanged since the
        // last trigger that populated a still-visible popup, skip the whole
        // trigger body. Two reasons:
        //   1. `suggest_sync` would return the same results — redundant work.
        //   2. The empty-sync + no-async branch below calls `dismiss()`,
        //      which would nuke a popup that had been populated by a prior
        //      trigger's async generator merge (the sync pass sees empty,
        //      but the visible content came from async). See the bug-repro
        //      test `test_trigger_idempotent_when_buffer_unchanged`.
        // `dismiss()` invalidates the fingerprint, and a genuine buffer
        // edit produces a different fingerprint — so ESC-dismiss and real
        // edits both take the full trigger path as before. The async
        // merge path (`try_merge_dynamic`) is separate and unaffected.
        let fingerprint = buffer_fingerprint(&buffer, cursor, shell_env.as_ref());
        if self.visible && self.last_trigger_fingerprint == Some(fingerprint) {
            return;
        }

        let ctx = parse_command_context(&buffer, cursor);

        // Abort any in-flight generator task before dropping the receiver,
        // otherwise the spawned task leaks (tx.send blocks on dropped rx).
        if let Some(handle) = self.dynamic_task.take() {
            handle.abort();
        }
        self.dynamic_rx = None;
        self.dynamic_ctx = None;
        self.feedback = AsyncFeedback::Idle;
        self.pending_failed.clear();
        self.pending_empty_count = 0;

        self.buffer_generation = self.buffer_generation.wrapping_add(1);

        latency::triggered();
        self.suggest_cwd.clone_from(&cwd);
        let sync_result = latency::sync_suggest(|| {
            self.engine
                .suggest_sync_with_env(&ctx, &cwd, &buffer, shell_env.as_ref())
        });

        match sync_result {
            Ok(result) if !result.suggestions.is_empty() => {
                self.replace_suggestions_and_reset_overlay(result.suggestions);
                self.visible = true;
                self.spawn_generators(
                    result.script_generators,
                    result.git_generators,
                    result.provider_generators,
                    &ctx,
                    &cwd,
                    shell_env.clone(),
                );
                self.render_at(stdout, cursor_row, cursor_col, screen_rows, screen_cols);
                self.last_trigger_fingerprint = Some(fingerprint);
            }
            Ok(result) => {
                let has_async = !result.script_generators.is_empty()
                    || !result.git_generators.is_empty()
                    || !result.provider_generators.is_empty();
                if has_async {
                    // No static suggestions but generators are pending.
                    // If a popup is currently visible (e.g. from a previous
                    // trigger with static results), dismiss it first — the
                    // old popup's screen contents, selection state, and any
                    // in-flight task must all be cleared before spawning new
                    // generators. dismiss() handles clear_popup, abort of
                    // dynamic_task, and resetting visible/suggestions/layout.
                    if self.visible {
                        self.dismiss(stdout);
                    }
                    // Don't set visible yet — that would intercept navigation
                    // keys while the popup is empty. The popup becomes visible
                    // when try_merge_dynamic receives non-empty results.
                    self.spawn_generators(
                        result.script_generators,
                        result.git_generators,
                        result.provider_generators,
                        &ctx,
                        &cwd,
                        shell_env.clone(),
                    );
                } else if self.visible {
                    self.dismiss(stdout);
                }
            }
            Err(e) => {
                tracing::debug!("suggest_sync failed: {e}");
                if self.visible {
                    self.dismiss(stdout);
                }
            }
        }
    }

    /// Synchronous phase of the bounded-block trigger for the debounce path.
    ///
    /// Runs `suggest_sync`, paints sync-only results, and spawns generators.
    /// If `render_block_ms > 0` and a high-priority generator is pending,
    /// returns `TriggerPrepared::NeedsBlock` with the channel receiver so the
    /// debounce loop can `await` the bounded window **outside** the
    /// `std::sync::Mutex` lock. Otherwise returns `TriggerPrepared::Painted`.
    ///
    /// Render bytes are appended to `stdout`. Caller writes them to stdout
    /// after releasing the lock.
    pub fn prepare_trigger_with_block(
        &mut self,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut Vec<u8>,
    ) -> TriggerPrepared {
        if self.shows_only_ghost_text() {
            self.find_only_match(parser);
            return TriggerPrepared::Painted;
        }
        let block_ms = self.render_block_ms;

        // Extract parser state.
        let (buffer, cursor, cwd, shell_env, cursor_row, cursor_col, screen_rows, screen_cols) =
            match parser.lock() {
                Ok(mut p) => {
                    if p.state_mut().take_cpr_synced() {
                        self.overlay_scroll_deficit = 0;
                    }
                    let state = p.state();
                    let buffer = state.command_buffer().unwrap_or("").to_string();
                    let cursor = state.buffer_cursor();
                    let cwd = state.cwd().cloned().unwrap_or_else(|| PathBuf::from("."));
                    let shell_env = state.shell_env().cloned();
                    let (cursor_row, cursor_col) = state.cursor_position();
                    let (screen_rows, screen_cols) = state.screen_dimensions();
                    (
                        buffer,
                        cursor,
                        cwd,
                        shell_env,
                        cursor_row,
                        cursor_col,
                        screen_rows,
                        screen_cols,
                    )
                }
                Err(e) => {
                    tracing::warn!(
                        "parser mutex poisoned in prepare_trigger_with_block: {e} — skipping"
                    );
                    return TriggerPrepared::Painted;
                }
            };

        if buffer.is_empty() {
            if self.visible {
                self.dismiss(stdout);
            }
            return TriggerPrepared::Painted;
        }

        let fingerprint = buffer_fingerprint(&buffer, cursor, shell_env.as_ref());
        if self.visible && self.last_trigger_fingerprint == Some(fingerprint) {
            return TriggerPrepared::Painted;
        }

        let ctx = parse_command_context(&buffer, cursor);

        if let Some(handle) = self.dynamic_task.take() {
            handle.abort();
        }
        self.dynamic_rx = None;
        self.dynamic_ctx = None;
        self.feedback = AsyncFeedback::Idle;
        self.pending_failed.clear();
        self.pending_empty_count = 0;
        self.buffer_generation = self.buffer_generation.wrapping_add(1);

        latency::triggered();
        self.suggest_cwd.clone_from(&cwd);
        let result = match latency::sync_suggest(|| {
            self.engine
                .suggest_sync_with_env(&ctx, &cwd, &buffer, shell_env.as_ref())
        }) {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("suggest_sync failed in prepare_trigger_with_block: {e}");
                if self.visible {
                    self.dismiss(stdout);
                }
                return TriggerPrepared::Painted;
            }
        };

        let has_async = !result.script_generators.is_empty()
            || !result.git_generators.is_empty()
            || !result.provider_generators.is_empty();
        let needs_block = block_ms > 0 && has_async && result.has_pending_high_priority();

        let sync_suggestions = result.suggestions;

        // Dismiss any stale popup BEFORE spawning generators. `dismiss()`
        // aborts `dynamic_task` and clears `dynamic_rx`, which would close
        // the channel a freshly-spawned generator writes to and leave Phase
        // 2 awaiting a dead receiver.
        if sync_suggestions.is_empty() && self.visible {
            self.dismiss(stdout);
        }

        // Spawn generators (consumes script/git/provider vecs).
        if has_async {
            self.spawn_generators(
                result.script_generators,
                result.git_generators,
                result.provider_generators,
                &ctx,
                &cwd,
                shell_env.clone(),
            );
        }

        if needs_block {
            // Take the rx out of self. The caller awaits it outside the lock,
            // then calls apply_block_result to merge and repaint.
            if let Some(rx) = self.dynamic_rx.take() {
                // Paint sync-only to give immediate feedback while waiting.
                if !sync_suggestions.is_empty() {
                    self.replace_suggestions_and_reset_overlay(sync_suggestions.clone());
                    self.visible = true;
                    self.render_at(stdout, cursor_row, cursor_col, screen_rows, screen_cols);
                }

                return TriggerPrepared::NeedsBlock {
                    rx,
                    sync_suggestions,
                    block_ms,
                    cursor_row,
                    cursor_col,
                    screen_rows,
                    screen_cols,
                    fingerprint,
                    current_word: ctx.current_word.clone(),
                };
            }
        }

        // No block needed — paint sync-only and let dynamic_merge_loop handle async.
        if !sync_suggestions.is_empty() {
            self.replace_suggestions_and_reset_overlay(sync_suggestions);
            self.visible = true;
            self.render_at(stdout, cursor_row, cursor_col, screen_rows, screen_cols);
            self.last_trigger_fingerprint = Some(fingerprint);
        }

        TriggerPrepared::Painted
    }

    /// Apply the result of the bounded-block window after the debounce loop
    /// awaited the async generator outside the mutex lock.
    #[allow(clippy::too_many_arguments)] // all args are genuinely independent
    pub fn apply_block_result(
        &mut self,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut Vec<u8>,
        maybe_async: Option<DynamicResult>,
        rx_after_recv: Option<mpsc::Receiver<DynamicResult>>,
        rx_on_timeout: Option<mpsc::Receiver<DynamicResult>>,
        sync_suggestions: Vec<Suggestion>,
        _cursor_row: u16,
        _cursor_col: u16,
        _screen_rows: u16,
        _screen_cols: u16,
        fingerprint: TriggerFingerprint,
        _current_word: &str,
    ) {
        let was_timeout = rx_on_timeout.is_some();
        if let Some(rx) = rx_on_timeout {
            self.dynamic_rx = Some(rx);
        }

        if was_timeout {
            // Sync-only was already painted in prepare_trigger_with_block;
            // dynamic_merge_loop will merge the late result.
            self.last_trigger_fingerprint = Some(fingerprint);
            return;
        }

        let mut messages = maybe_async.into_iter().collect::<Vec<_>>();
        let mut disconnected = rx_after_recv.is_none();
        if let Some(mut rx) = rx_after_recv {
            loop {
                match rx.try_recv() {
                    Ok(message) => messages.push(message),
                    Err(mpsc::error::TryRecvError::Empty) => {
                        self.dynamic_rx = Some(rx);
                        break;
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.dynamic_rx = None;
            self.dynamic_task = None;
        }
        let aggregation = AsyncFeedback::aggregate(messages);
        self.pending_failed.extend(aggregation.failed);
        self.pending_empty_count += aggregation.empty_count;
        if aggregation.loaded.is_empty() {
            if disconnected {
                self.dynamic_ctx = None;
            }
            let now = std::time::Instant::now();
            self.feedback = if !disconnected {
                self.feedback.clone()
            } else if !self.pending_failed.is_empty() && !sync_suggestions.is_empty() {
                AsyncFeedback::PartialError {
                    failed: std::mem::take(&mut self.pending_failed),
                    since: now,
                }
            } else if self.pending_empty_count > 0 && !sync_suggestions.is_empty() {
                AsyncFeedback::Idle
            } else {
                AsyncFeedback::terminal_for_outcome(
                    false,
                    &self.pending_failed,
                    self.pending_empty_count,
                    now,
                )
            };
            if disconnected {
                self.pending_failed.clear();
                self.pending_empty_count = 0;
            }
            self.feedback_tick_notify.notify_one();
            if self.visible || self.feedback.is_terminal() || self.feedback.is_loading() {
                self.render(parser, stdout);
            }
            self.last_trigger_fingerprint = Some(fingerprint);
            return;
        }
        let async_results = aggregation.loaded;
        let now = std::time::Instant::now();
        self.feedback = if disconnected {
            AsyncFeedback::terminal_for_outcome(
                !async_results.is_empty(),
                &self.pending_failed,
                self.pending_empty_count,
                now,
            )
        } else {
            self.feedback.clone()
        };
        if disconnected {
            self.pending_failed.clear();
            self.pending_empty_count = 0;
        }
        self.feedback_tick_notify.notify_one();

        // Re-check that the buffer hasn't drifted while we were awaiting
        // the generator. The captured `cursor_row` / `cursor_col` /
        // `current_word` / `fingerprint` are all from the spawn site
        // ~block_ms ago; merging against a freshly-typed buffer would rank
        // the wrong query and paint at the wrong cursor row.
        let (live_ctx, cwd) = match self.check_merge_staleness(parser) {
            MergeFreshness::Fresh { ctx, cwd } => (ctx, cwd),
            MergeFreshness::Stale => {
                self.dynamic_rx = None;
                self.dynamic_ctx = None;
                self.dynamic_task = None;
                self.feedback = AsyncFeedback::Idle;
                self.pending_failed.clear();
                self.pending_empty_count = 0;
                if self.visible {
                    self.render(parser, stdout);
                }
                return;
            }
            MergeFreshness::PoisonedLock => return,
        };

        let mut all = sync_suggestions;
        let async_results = adopt_changed_files(&mut all, async_results);
        let extras = merge_dedup_against(&all, async_results);
        all.extend(extras);
        // Mirror try_merge_dynamic: rank against the LIVE query so a
        // user keystroke during the bounded wait re-filters the pool
        // instead of ranking against the stale spawn-time word.
        let mut all = self.rerank_live(&live_ctx, &cwd, all);
        self.mark_file_status(&mut all);

        self.replace_suggestions_and_reset_overlay(all);
        self.visible = true;
        if disconnected {
            self.dynamic_ctx = None;
        }
        // Render against live cursor/screen geometry. The logical word can be
        // unchanged while shell output, wrapping, or viewport scroll moved the
        // visual cursor since the bounded-block trigger captured its geometry.
        self.render(parser, stdout);
        self.last_trigger_fingerprint = Some(fingerprint);
    }

    /// Spawn an async task to run pre-resolved generators (script + git).
    /// Results arrive via `dynamic_rx` and Task E renders them via `dynamic_notify`.
    ///
    /// Takes `Arc<GeneratorSpec>` rather than the bare struct so the
    /// `SyncResult` → `spawn_generators` → `run_generators` chain is a
    /// refcount bump instead of a deep clone of `Vec<Transform>` + argv on
    /// every keystroke trigger.
    fn spawn_generators(
        &mut self,
        script_generators: Vec<std::sync::Arc<gc_suggest::specs::GeneratorSpec>>,
        mut git_generators: Vec<gc_suggest::git::GitQueryKind>,
        mut provider_generators: Vec<gc_suggest::providers::ProviderResolution>,
        ctx: &gc_buffer::CommandContext,
        cwd: &std::path::Path,
        shell_env: Option<HashMap<String, String>>,
    ) {
        {
            let crashed = lock_crashed(&self.crashed_providers);
            if !crashed.is_empty() {
                git_generators.retain(|kind| !crashed.contains(&ProviderTag::Git(*kind)));
                provider_generators
                    .retain(|res| !crashed.contains(&ProviderTag::Provider(res.kind)));
            }
        }
        if script_generators.is_empty()
            && git_generators.is_empty()
            && provider_generators.is_empty()
        {
            return;
        }
        let has_aws_sdk_provider = provider_generators
            .iter()
            .any(|resolution| resolution.kind == gc_suggest::providers::ProviderKind::AwsSdk);
        let (script_generators, aws_sdk_fallback_generators): (
            Vec<std::sync::Arc<gc_suggest::specs::GeneratorSpec>>,
            Vec<std::sync::Arc<gc_suggest::specs::GeneratorSpec>>,
        ) = if has_aws_sdk_provider {
            script_generators
                .into_iter()
                .partition(|gen| !is_aws_sdk_fallback_generator(gen))
        } else {
            (script_generators, Vec::new())
        };
        // Snapshot the command context so try_merge_dynamic can drop results
        // if the user typed a different command/subcommand/flag while
        // generators were running. Pin current_word only for generators that
        // receive it as an input; plain scripts and providers use it as a
        // merge-time fuzzy prefix instead.
        let uses_current_word = script_generators
            .iter()
            .chain(aws_sdk_fallback_generators.iter())
            .any(|gen| generator_depends_on_current_word(gen));
        self.dynamic_ctx = Some(DynamicCtxSnapshot::capture(ctx, uses_current_word));
        self.spawned_generation = self.buffer_generation;
        let (tx, rx) = mpsc::channel::<DynamicResult>(8);
        self.dynamic_rx = Some(rx);
        // Refreshing file markers adds no rows: don't announce it.
        let adds_rows = !script_generators.is_empty()
            || !aws_sdk_fallback_generators.is_empty()
            || !provider_generators.is_empty()
            || git_generators
                .iter()
                .any(|kind| *kind != gc_suggest::git::GitQueryKind::FileMarks);
        self.feedback = if adds_rows {
            AsyncFeedback::Loading {
                spawned_at: std::time::Instant::now(),
            }
        } else {
            AsyncFeedback::Idle
        };
        self.dynamic_cwd = Some(cwd.to_path_buf());
        self.pending_failed.clear();
        self.pending_empty_count = 0;
        self.feedback_tick_notify.notify_one();
        let engine = Arc::clone(&self.engine);
        let ctx = ctx.clone();
        let cwd = cwd.to_path_buf();
        let timeout = self.generator_timeout_ms;
        let notify = Arc::clone(&self.dynamic_notify);
        let crashed_git = Arc::clone(&self.crashed_providers);
        let crashed_providers = Arc::clone(&self.crashed_providers);
        let handle = tokio::spawn(async move {
            // Build ProviderCtx once — the env snapshot is shared across
            // every provider in this resolution pass. Skip the
            // `std::env::vars().collect()` walk when no provider is
            // scheduled this pass: script-only specs hit this branch on
            // every keystroke, and no current provider reads `ctx.env`,
            // so the collected map would be dead weight on the hot path.
            let env = Arc::new(build_env_snapshot(
                !provider_generators.is_empty(),
                shell_env.as_ref(),
            ));
            let script_env = shell_env.map(Arc::new);
            // Base provider ctx; `resolve_provider_kinds` overlays
            // per-resolution params onto cloned contexts before
            // dispatching each provider.
            let provider_ctx = Arc::new(gc_suggest::providers::ProviderCtx {
                cwd: cwd.clone(),
                env,
                current_token: ctx.current_word.clone(),
                params: Arc::new(std::collections::BTreeMap::new()),
            });

            // Per-kind dispatch so each git/provider failure surfaces with its own ProviderTag.
            let git_engine = Arc::clone(&engine);
            let git_cwd = cwd.clone();
            let git_query = ctx.current_word.clone();
            let git_kinds = git_generators.clone();
            let git_args = ctx.args.clone();
            let git_fut = async move {
                let mut out = Vec::with_capacity(git_kinds.len());
                for kind in git_kinds {
                    let mut res = crash::contain_provider("git provider", async {
                        crash::test_panic("git-provider");
                        git_engine
                            .resolve_git_kind(kind, &git_cwd, &git_query)
                            .await
                    })
                    .await
                    .unwrap_or_else(|_| Err(turn_off(&crashed_git, ProviderTag::Git(kind))));
                    if let Ok(files) = &mut res {
                        // Files already on the line (`git add a b `).
                        files.retain(|s| s.file_status.is_none() || !git_args.contains(&s.text));
                    }
                    out.push((kind, res));
                }
                // `git diff` takes files and branches. The files come first,
                // even before the current branch.
                if out
                    .iter()
                    .any(|(kind, _)| matches!(kind, gc_suggest::git::GitQueryKind::ChangedFiles(_)))
                {
                    for (_, res) in &mut out {
                        for s in res.iter_mut().flatten() {
                            if s.kind == gc_suggest::SuggestionKind::GitBranch {
                                s.priority = None;
                            }
                        }
                    }
                }
                out
            };
            let provider_engine = Arc::clone(&engine);
            let provider_query = ctx.current_word.clone();
            let mut provider_resolutions = provider_generators.clone();
            // Providers in NEEDS_PREV_ARG (e.g. defaults_keys) receive the
            // previously-typed positional argument via params["prev_arg"]
            // so `defaults read <domain> <key>` can dispatch with the
            // resolved domain. Empty arg list is a noop.
            if let Some(prev) = ctx.args.last() {
                gc_suggest::providers::inject_prev_arg(&mut provider_resolutions, prev);
            }
            let provider_ctx_for_fut = Arc::clone(&provider_ctx);
            let provider_fut = async move {
                let mut out = Vec::with_capacity(provider_resolutions.len());
                // One at a time, so that a panic is pinned on its provider.
                for resolution in &provider_resolutions {
                    let resolved = crash::contain_provider(
                        "native provider",
                        provider_engine.resolve_provider_kinds(
                            std::slice::from_ref(resolution),
                            &provider_ctx_for_fut,
                            &provider_query,
                        ),
                    )
                    .await;
                    match resolved {
                        Ok(results) => out.extend(results),
                        Err(_) => {
                            let tag = ProviderTag::Provider(resolution.kind);
                            out.push((resolution.kind, Err(turn_off(&crashed_providers, tag))));
                        }
                    }
                }
                out
            };
            let (script_res, git_results, provider_results) = tokio::join!(
                engine.run_generators_with_env(
                    &script_generators,
                    &ctx,
                    &cwd,
                    timeout,
                    script_env.clone(),
                ),
                git_fut,
                provider_fut,
            );
            let should_run_aws_sdk_fallback = !aws_sdk_fallback_generators.is_empty()
                && provider_results
                    .iter()
                    .any(|(kind, _)| *kind == gc_suggest::providers::ProviderKind::AwsSdk)
                && provider_results
                    .iter()
                    .filter(|(kind, _)| *kind == gc_suggest::providers::ProviderKind::AwsSdk)
                    .all(|(_, result)| match result {
                        Ok(results) => results.is_empty(),
                        Err(_) => true,
                    });

            if !script_generators.is_empty() {
                let provider = ProviderTag::Script(ctx.command.clone().unwrap_or_default());
                let message = match script_res {
                    Ok(results) if results.is_empty() => DynamicResult::Empty { provider },
                    Ok(results) => DynamicResult::Loaded {
                        provider,
                        suggestions: results,
                    },
                    Err(e) => {
                        tracing::warn!("dynamic suggestions failed: {e}");
                        DynamicResult::Error {
                            provider,
                            message: e.to_string(),
                        }
                    }
                };
                if tx.send(message).await.is_err() {
                    return;
                }
            }

            for (kind, result) in git_results {
                let provider = ProviderTag::Git(kind);
                let message = match result {
                    Ok(results) if results.is_empty() => DynamicResult::Empty { provider },
                    Ok(results) => DynamicResult::Loaded {
                        provider,
                        suggestions: results,
                    },
                    Err(e) => {
                        tracing::warn!("git suggestions failed ({kind:?}): {e}");
                        DynamicResult::Error {
                            provider,
                            message: e.to_string(),
                        }
                    }
                };
                if tx.send(message).await.is_err() {
                    return;
                }
            }

            for (kind, result) in provider_results {
                let provider = ProviderTag::Provider(kind);
                let message = match result {
                    Ok(results) if results.is_empty() => DynamicResult::Empty { provider },
                    Ok(results) => DynamicResult::Loaded {
                        provider,
                        suggestions: results,
                    },
                    Err(e) => {
                        tracing::warn!("provider suggestions failed ({kind:?}): {e}");
                        DynamicResult::Error {
                            provider,
                            message: e.to_string(),
                        }
                    }
                };
                if tx.send(message).await.is_err() {
                    return;
                }
            }

            if should_run_aws_sdk_fallback {
                let provider = ProviderTag::Script(ctx.command.clone().unwrap_or_default());
                let message = match engine
                    .run_generators_with_env(
                        &aws_sdk_fallback_generators,
                        &ctx,
                        &cwd,
                        timeout,
                        script_env.clone(),
                    )
                    .await
                {
                    Ok(results) if results.is_empty() => DynamicResult::Empty { provider },
                    Ok(results) => DynamicResult::Loaded {
                        provider,
                        suggestions: results,
                    },
                    Err(e) => {
                        tracing::warn!("aws sdk fallback suggestions failed: {e}");
                        DynamicResult::Error {
                            provider,
                            message: e.to_string(),
                        }
                    }
                };
                if tx.send(message).await.is_err() {
                    return;
                }
            }
            // Drop tx BEFORE notifying so Task E sees Disconnected on
            // the first try_recv after wake. Otherwise on a multi-threaded
            // runtime Task E can wake and read rx while this task is still
            // executing its local drops, getting Empty instead of
            // Disconnected — and Empty leaves dynamic_rx = Some, which
            // pins the loading indicator on forever with no further
            // notifications coming.
            drop(tx);
            // Always notify so Task E clears the loading indicator,
            // even when generators returned empty or errored.
            notify.notify_one();
        });
        self.dynamic_task = Some(handle);
    }

    /// Re-acquire parser state and verify that an in-flight generator's
    /// spawn-time context still matches the user's current buffer.
    ///
    /// On `Fresh`, the caller proceeds with the merge and uses the returned
    /// live context. On `Stale`, the caller drops the results and
    /// repaints to clear the loading indicator. On `PoisonedLock`, the caller
    /// returns without re-rendering — the next `parser.lock()` would just
    /// log-and-skip again.
    fn check_merge_staleness(&mut self, parser: &Arc<Mutex<TerminalParser>>) -> MergeFreshness {
        let (current_ctx, cwd) = {
            let p = match parser.lock() {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(
                        "parser lock poisoned during dynamic merge re-rank: {e} — \
                         disabling dynamic_rx"
                    );
                    self.dynamic_rx = None;
                    self.dynamic_ctx = None;
                    self.dynamic_task = None;
                    return MergeFreshness::PoisonedLock;
                }
            };
            let state = p.state();
            let buffer = state.command_buffer().unwrap_or("");
            let cursor = state.buffer_cursor();
            let cwd = state.cwd().cloned().unwrap_or_else(|| PathBuf::from("."));
            (parse_command_context(buffer, cursor), cwd)
        };

        if self.spawned_generation != self.buffer_generation {
            self.dynamic_ctx = None;
            return MergeFreshness::Stale;
        }

        let stale = match &self.dynamic_ctx {
            Some(spawned) => spawned.is_stale_against(&current_ctx),
            None => true,
        };
        if stale {
            return MergeFreshness::Stale;
        }
        MergeFreshness::Fresh {
            ctx: current_ctx,
            cwd,
        }
    }

    /// Check for pending dynamic (script generator) results and merge them
    /// into the current suggestions. Returns `true` if the popup was updated.
    pub fn try_merge_dynamic(
        &mut self,
        parser: &Arc<Mutex<TerminalParser>>,
        stdout: &mut dyn Write,
    ) -> bool {
        let mut messages = Vec::new();
        let mut disconnected = false;
        {
            let rx = match self.dynamic_rx.as_mut() {
                Some(rx) => rx,
                None => return false,
            };
            loop {
                match rx.try_recv() {
                    Ok(message) => messages.push(message),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        if messages.is_empty() {
            if disconnected {
                self.dynamic_rx = None;
                self.dynamic_ctx = None;
                self.dynamic_task = None;
                let now = std::time::Instant::now();
                self.feedback = if !self.pending_failed.is_empty() && !self.suggestions.is_empty() {
                    AsyncFeedback::PartialError {
                        failed: std::mem::take(&mut self.pending_failed),
                        since: now,
                    }
                } else if self.pending_empty_count > 0 && !self.suggestions.is_empty() {
                    AsyncFeedback::Idle
                } else {
                    AsyncFeedback::terminal_for_outcome(
                        false,
                        &self.pending_failed,
                        self.pending_empty_count,
                        now,
                    )
                };
                self.pending_failed.clear();
                self.pending_empty_count = 0;
                self.feedback_tick_notify.notify_one();
                if self.visible {
                    self.render(parser, stdout);
                }
            }
            return false;
        }

        let aggregation = AsyncFeedback::aggregate(messages);
        self.pending_failed.extend(aggregation.failed);
        self.pending_empty_count += aggregation.empty_count;

        if disconnected {
            self.dynamic_rx = None;
            self.dynamic_task = None;
        }

        if aggregation.loaded.is_empty() {
            if disconnected {
                self.dynamic_ctx = None;
            }
            let now = std::time::Instant::now();
            self.feedback = if !disconnected {
                self.feedback.clone()
            } else if !self.pending_failed.is_empty() && !self.suggestions.is_empty() {
                AsyncFeedback::PartialError {
                    failed: std::mem::take(&mut self.pending_failed),
                    since: now,
                }
            } else if self.pending_empty_count > 0 && !self.suggestions.is_empty() {
                AsyncFeedback::Idle
            } else {
                AsyncFeedback::terminal_for_outcome(
                    false,
                    &self.pending_failed,
                    self.pending_empty_count,
                    now,
                )
            };
            if disconnected {
                self.pending_failed.clear();
                self.pending_empty_count = 0;
            }
            self.feedback_tick_notify.notify_one();
            // The generator may have been there only to refresh the markers.
            let mut rows = std::mem::take(&mut self.suggestions);
            self.mark_file_status(&mut rows);
            self.suggestions = rows;
            self.render(parser, stdout);
            return !matches!(self.feedback, AsyncFeedback::Idle);
        }

        {
            let dynamic_results = aggregation.loaded;
            let now = std::time::Instant::now();
            let previous_feedback = self.feedback.clone();
            self.feedback = if disconnected {
                AsyncFeedback::terminal_for_outcome(
                    !dynamic_results.is_empty(),
                    &self.pending_failed,
                    self.pending_empty_count,
                    now,
                )
            } else {
                previous_feedback
            };
            if disconnected {
                self.pending_failed.clear();
                self.pending_empty_count = 0;
            }
            self.feedback_tick_notify.notify_one();
            if disconnected {
                self.dynamic_rx = None;
                // The generator task has completed (it sent its results and
                // dropped tx). The JoinHandle is now a no-op for `.abort()`
                // but we still clear it so dismiss()/trigger() don't rely
                // on an already-completed handle for their orphan-task
                // cleanup guarantees.
                self.dynamic_task = None;
            }
            let (ctx, cwd) = match self.check_merge_staleness(parser) {
                MergeFreshness::Fresh { ctx, cwd } => (ctx, cwd),
                MergeFreshness::Stale => {
                    self.dynamic_rx = None;
                    self.dynamic_ctx = None;
                    self.dynamic_task = None;
                    self.feedback = AsyncFeedback::Idle;
                    self.pending_failed.clear();
                    self.pending_empty_count = 0;
                    if self.visible {
                        self.render(parser, stdout);
                    }
                    return false;
                }
                MergeFreshness::PoisonedLock => return false,
            };

            // Activate popup if it wasn't visible yet (async-only path:
            // no static suggestions, generators produced the results).
            if !self.visible {
                self.visible = true;
                self.overlay.reset();
                self.reset_detail_debounce_state();
            }

            let dynamic_results = adopt_changed_files(&mut self.suggestions, dynamic_results);
            let extras = merge_dedup_against(&self.suggestions, dynamic_results);
            self.suggestions.extend(extras);
            let merged = std::mem::take(&mut self.suggestions);
            let mut merged = self.rerank_live(&ctx, &cwd, merged);
            self.mark_file_status(&mut merged);
            self.suggestions = merged;
            // The rerank above reorders self.suggestions in place, so any
            // displayed_detail_idx captured pre-rerank now points at a
            // different suggestion. Clear the debounce state so a stale
            // index can't paint a mismatched description while the window
            // is still active.
            self.reset_detail_debounce_state();
            self.reselect_word_accept_target();

            if self.suggestions.is_empty() {
                self.dismiss(stdout);
                return true;
            }
            if disconnected {
                self.dynamic_ctx = None;
            }

            self.render(parser, stdout);
            true
        }
    }

    /// Mark file rows with the git status an async generator may have just
    /// refreshed.
    fn mark_file_status(&self, suggestions: &mut [Suggestion]) {
        if let Some(cwd) = &self.dynamic_cwd {
            self.engine.mark_file_status(suggestions, cwd);
        }
    }

    fn render(&mut self, parser: &Arc<Mutex<TerminalParser>>, stdout: &mut dyn Write) {
        // Poison handling mirrors Task B in proxy.rs: if the parser mutex
        // is poisoned (another task panicked while holding it), log and
        // skip this render rather than propagating the panic. The popup
        // will simply not update on this tick; the next render attempt is
        // driven by further PTY input.
        let (cursor_row, cursor_col, screen_rows, screen_cols) = match parser.lock() {
            Ok(p) => {
                let state = p.state();
                let (cr, cc) = state.cursor_position();
                let (sr, sc) = state.screen_dimensions();
                (cr, cc, sr, sc)
            }
            Err(e) => {
                tracing::warn!("parser mutex poisoned in render: {e} — skipping render");
                return;
            }
        };
        self.render_at(stdout, cursor_row, cursor_col, screen_rows, screen_cols);
    }

    fn render_at(
        &mut self,
        stdout: &mut dyn Write,
        cursor_row: u16,
        cursor_col: u16,
        screen_rows: u16,
        screen_cols: u16,
    ) {
        // `bump_output_epoch` stays OUTSIDE the frame — exactly one bump per
        // render_at call regardless of strategy.
        self.bump_output_epoch();

        let feedback = self.current_feedback_kind();
        let additional_scroll = popup_additional_scroll_deficit(
            &self.suggestions,
            cursor_row,
            screen_rows,
            screen_cols,
            self.max_visible,
            self.min_popup_width,
            &self.theme,
            self.overlay_scroll_deficit,
            &feedback,
        );

        let feedback_only_repaint_after_scroll = self.suggestions.is_empty()
            && !matches!(&feedback, FeedbackKind::None)
            && self.overlay_scroll_deficit > 0;

        // Stage every overlay byte into inner_buf first.  All calls here are
        // normal method calls on &mut self — no borrow-checker issue.  The
        // resulting bytes are then handed to with_overlay_update_frame so the
        // entire update is enclosed in exactly ONE balanced DECSET 2026 pair
        // on Synchronized terminals.  On PreRenderBuffer terminals the frame
        // helper is a no-op and the single write_all below provides atomicity.
        let mut inner_buf = Vec::with_capacity(2048);

        // 1. Clear prior popup if no scroll is needed.
        let can_clear_old = additional_scroll == 0 && !feedback_only_repaint_after_scroll;
        if can_clear_old {
            if let Some(ref layout) = self.last_layout {
                gc_overlay::clear_popup_unframed(&mut inner_buf, layout);
            }
            // Clear the previous detail box in lockstep so it can't survive a
            // popup repaint as a ghost rectangle.
            if let Some(ref det) = self.last_detail_layout {
                clear_detail_box(&mut inner_buf, det);
            }
        }

        // 2. Compute the post-scroll position of any old detail layout.
        let scrolled_old_detail_layout = if additional_scroll > 0 {
            self.last_detail_layout
                .as_ref()
                .and_then(|det| detail_layout_after_scroll(det, additional_scroll))
        } else {
            None
        };

        // 3. Render new popup (unframed — no sync markers).
        let layout = gc_overlay::render_popup_unframed(
            &mut inner_buf,
            &self.suggestions,
            &self.overlay,
            cursor_row,
            cursor_col,
            screen_rows,
            screen_cols,
            self.max_visible,
            self.min_popup_width,
            self.max_popup_width,
            &self.theme,
            self.overlay_scroll_deficit,
            feedback,
        );

        // 4. Detail-box pass (render_detail_box is already unframed).
        let new_detail_layout =
            self.maybe_render_detail(&mut inner_buf, &layout, screen_rows, screen_cols);

        // 5. Clear scrolled-out portions of old detail (unframed).
        if let Some(ref old_detail) = scrolled_old_detail_layout {
            let mut covers = vec![OverlayRect::from_popup(&layout)];
            if let Some(ref new_detail) = new_detail_layout {
                covers.push(OverlayRect::from_detail(new_detail));
            }
            clear_detail_box_uncovered_by(&mut inner_buf, old_detail, &covers);
        }

        // Wrap the entire update in ONE sync frame.  On Synchronized profiles
        // this emits exactly one begin_sync / end_sync pair around all the
        // bytes staged above.  On PreRenderBuffer profiles the helper is a
        // transparent pass-through.  If inner_buf is empty (no-op render) the
        // helper short-circuits and buf stays empty — no 16-byte no-op pair.
        let mut buf = Vec::with_capacity(inner_buf.len() + 16);
        gc_overlay::with_overlay_update_frame(&mut buf, &self.terminal_profile, |b| {
            b.extend_from_slice(&inner_buf);
        });

        if !buf.is_empty() {
            let _ = stdout.write_all(&buf);
            let _ = stdout.flush();
        }
        self.overlay_render_generation = self.overlay_render_generation.wrapping_add(1);
        self.pending_overlay_cleanup = None;
        self.pending_overlay_render = Some(PendingOverlayRender {
            token: OverlayRenderToken(self.overlay_render_generation),
            layout,
            detail_layout: new_detail_layout,
        });
    }

    /// Render the adjacent description box when enabled and layout-fitting.
    /// While the debounce window is active, this may keep rendering the
    /// previously displayed suggestion's detail instead of the current
    /// selection. Returns the new `last_detail_layout` value.
    ///
    /// Within the throttle window, `displayed_detail_idx` is held fixed so
    /// rapid arrow navigation doesn't visually thrash the box; a one-shot
    /// timer is spawned to fire `detail_redraw_notify` after the window
    /// elapses, prompting the proxy to re-render.
    fn maybe_render_detail(
        &mut self,
        buf: &mut Vec<u8>,
        main_layout: &PopupLayout,
        screen_rows: u16,
        screen_cols: u16,
    ) -> Option<DetailLayout> {
        if self.detail_box_mode == DescriptionBoxMode::Off {
            self.detail_debounce.displayed_idx = None;
            return None;
        }
        if main_layout.height == 0 || self.suggestions.is_empty() {
            self.detail_debounce.displayed_idx = None;
            return None;
        }
        let Some(selected) = self.overlay.selected else {
            self.detail_debounce.displayed_idx = None;
            return None;
        };

        // Track selection changes for the detail-update throttle window.
        let selection_changed = self.detail_debounce.displayed_idx != Some(selected);
        let now = Instant::now();
        if selection_changed && self.detail_debounce.last_change_at.is_none() {
            self.detail_debounce.last_change_at = Some(now);
        }

        // Resolve which suggestion's description the box should display.
        let should_debounce = selection_changed
            && self.detail_debounce.displayed_idx.is_some()
            && self.detail_box_debounce_ms > 0;
        let target_idx = if should_debounce {
            let elapsed = self
                .detail_debounce
                .last_change_at
                .map(|t| now.saturating_duration_since(t).as_millis() as u64)
                .unwrap_or(u64::MAX);
            let shown_until = if elapsed < self.detail_box_debounce_ms {
                self.detail_box_debounce_ms
            } else if elapsed < self.detail_box_debounce_ms + PREVIEW_GRACE_MS
                && matches!(self.preview(selected), Preview::Loading)
            {
                // Usually there in a moment. Going straight to it spares the
                // box a flicker.
                self.detail_box_debounce_ms + PREVIEW_GRACE_MS
            } else {
                0
            };
            if elapsed < shown_until {
                // Still within the debounce window — keep showing the prior
                // detail (or skip rendering on the very first paint when no
                // prior idx exists). Schedule a wake-up so the next render
                // happens after the window expires.
                self.schedule_detail_debounce_wakeup(shown_until - elapsed);
                self.detail_debounce.displayed_idx
            } else {
                self.detail_debounce.last_change_at = None;
                Some(selected)
            }
        } else {
            self.detail_debounce.last_change_at = None;
            Some(selected)
        };

        let idx = target_idx?;
        let target_is_current_selection = idx == selected;
        let Some(suggestion) = self.suggestions.get(idx) else {
            if target_is_current_selection {
                self.detail_debounce.displayed_idx = Some(idx);
            }
            return None;
        };
        // Leave out a description that already fits in the main popup row —
        // no truncation, no information to add. Saves screen real estate for
        // short descriptions like git's "branch" / "current branch" labels.
        let desc = if description_overflows_main_popup(
            suggestion,
            main_layout,
            self.suggestions.len(),
            self.max_visible,
            self.theme.borders,
            screen_rows,
            self.theme.icons.cols(),
        ) {
            suggestion.description.clone().unwrap_or_default()
        } else {
            String::new()
        };
        let preview = match self.preview(idx) {
            Preview::Ready(lines) => lines,
            Preview::Loading => Arc::default(),
        };
        if desc.is_empty() && preview.is_empty() {
            self.detail_debounce.displayed_idx = Some(idx);
            return None;
        }

        let desc_lines = if desc.is_empty() {
            0
        } else {
            self.detail_box_lines
        };
        let Some(mut layout) = compute_detail_layout(
            main_layout,
            screen_rows,
            screen_cols,
            self.detail_box_max_width,
            desc_lines.saturating_add(preview.len() as u16),
            self.theme.borders,
        ) else {
            if target_is_current_selection {
                self.detail_debounce.displayed_idx = Some(idx);
            }
            return None;
        };

        let border_pad: u16 = if self.theme.borders { 2 } else { 0 };
        let lines = detail_lines(
            &desc,
            desc_lines
                .min(layout.height.saturating_sub(border_pad))
                .into(),
            &preview,
            layout.width.saturating_sub(border_pad).into(),
        );
        if !preview.is_empty() {
            layout.height = layout.height.min(lines.len() as u16 + border_pad);
        }
        render_detail_lines(buf, &layout, &lines, &self.theme);
        self.detail_debounce.displayed_idx = Some(idx);
        Some(layout)
    }

    /// The preview of a suggestion. Only loaded if it is the selected one, so
    /// that drawing the previous one doesn't cancel that.
    fn preview(&mut self, idx: usize) -> Preview {
        let target = self
            .suggestions
            .get(idx)
            .and_then(|s| PreviewTarget::of(s, &self.suggest_cwd, self.previews.kinds()));
        match target {
            None => Preview::Ready(Arc::default()),
            Some(target) if self.overlay.selected == Some(idx) => {
                self.previews.get(target, &self.detail_redraw_notify)
            }
            Some(target) => Preview::Ready(self.previews.loaded(&target)),
        }
    }

    /// Spawn a one-shot tokio task that fires `detail_redraw_notify` after
    /// `delay_ms`. Idempotent — multiple in-flight timers are guarded by
    /// `detail_debounce.pending`. Silently no-ops outside an async runtime
    /// (used in unit tests).
    fn schedule_detail_debounce_wakeup(&mut self, delay_ms: u64) {
        if self.detail_debounce.pending {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.detail_debounce.pending = true;
        let notify = Arc::clone(&self.detail_redraw_notify);
        handle.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms.max(1))).await;
            notify.notify_one();
        });
    }

    /// Called by the proxy from the detail-redraw loop. Resets the in-flight
    /// debounce flag so a subsequent selection change will spawn a fresh
    /// timer.
    pub fn clear_detail_debounce_pending(&mut self) {
        self.detail_debounce.pending = false;
    }

    /// Re-render into `buf` in response to a detail-debounce wake-up. No-op
    /// when no popup is currently visible (the wake-up could correspond to a
    /// since-dismissed popup).
    pub fn render_for_detail_redraw(
        &mut self,
        parser: &Arc<Mutex<TerminalParser>>,
        buf: &mut Vec<u8>,
    ) {
        if !self.visible || self.suggestions.is_empty() {
            return;
        }
        if self.detail_box_mode == DescriptionBoxMode::Off {
            return;
        }
        // Only re-render if the displayed detail idx actually trails the
        // current selection — avoids needless repaints when the user
        // navigated and stopped within the same item — or a preview is there
        // to be added to it.
        let preview_arrived = self.previews.take_arrived();
        if self.detail_debounce.displayed_idx == self.overlay.selected && !preview_arrived {
            return;
        }
        let (cursor_row, cursor_col, screen_rows, screen_cols) = match parser.lock() {
            Ok(p) => {
                let state = p.state();
                let (cr, cc) = state.cursor_position();
                let (sr, sc) = state.screen_dimensions();
                (cr, cc, sr, sc)
            }
            Err(e) => {
                tracing::warn!("parser mutex poisoned in detail redraw: {e}");
                return;
            }
        };
        // Collect render bytes via the standard pipeline. We intentionally
        // route through the same render_at the main loop uses so the
        // generation/cleanup token bookkeeping stays consistent.
        struct BufWriter<'a>(&'a mut Vec<u8>);
        impl<'a> Write for BufWriter<'a> {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = BufWriter(buf);
        self.render_at(
            &mut writer,
            cursor_row,
            cursor_col,
            screen_rows,
            screen_cols,
        );
    }

    fn current_feedback_kind(&self) -> FeedbackKind {
        match &self.feedback {
            AsyncFeedback::Idle => FeedbackKind::None,
            AsyncFeedback::Loading { spawned_at } => {
                let elapsed_ms = spawned_at.elapsed().as_millis() as u64;
                FeedbackKind::Loading {
                    frame: ((elapsed_ms / 80) % 10) as u8,
                }
            }
            AsyncFeedback::Empty { .. } => FeedbackKind::Empty,
            AsyncFeedback::Error { failed, .. } => {
                if failed.len() > 1 {
                    FeedbackKind::PartialError {
                        providers: failed.len().min(u8::MAX as usize) as u8,
                    }
                } else {
                    FeedbackKind::Error {
                        provider: if self.theme.show_provider_errors {
                            failed.first().cloned().unwrap_or_default()
                        } else {
                            String::new()
                        },
                    }
                }
            }
            AsyncFeedback::PartialError { failed, .. } => FeedbackKind::PartialError {
                providers: failed.len().min(u8::MAX as usize) as u8,
            },
        }
    }

    pub fn render_indicator_only(&mut self, stdout: &mut dyn Write) {
        let Some(layout) = self.last_layout.clone() else {
            return;
        };
        let feedback = self.current_feedback_kind();
        let mut buf = Vec::new();
        self.bump_output_epoch();
        render_indicator_row(&mut buf, &layout, &self.theme, feedback);
        let _ = stdout.write_all(&buf);
        let _ = stdout.flush();
    }

    pub fn clear_expired_feedback(&mut self, stdout: &mut dyn Write) -> bool {
        if self.feedback_dismiss_ms == 0 {
            return false;
        }
        if !self.feedback.is_terminal() {
            return false;
        }
        let Some(since) = self.feedback.since() else {
            return false;
        };
        if since.elapsed() < std::time::Duration::from_millis(self.feedback_dismiss_ms as u64) {
            return false;
        }
        // PartialError + suggestions present: drop only the indicator row, not the popup.
        if matches!(self.feedback, AsyncFeedback::PartialError { .. })
            && !self.suggestions.is_empty()
        {
            self.feedback = AsyncFeedback::Idle;
            if let Some(mut layout) = self.last_layout.clone() {
                if layout.height > 0 {
                    let borders = self.theme.borders;
                    let indicator_row = layout.start_row + layout.height - 1 - u16::from(borders);
                    let mut buf = Vec::with_capacity(layout.width as usize * 4 + 64);
                    self.bump_output_epoch();
                    buf.extend_from_slice(b"\x1b[s"); // save cursor
                    let _ = write!(
                        &mut buf,
                        "\x1b[{};{}H",
                        indicator_row + 1,
                        layout.start_col + 1
                    );
                    buf.extend(std::iter::repeat_n(b' ', layout.width as usize));
                    if borders {
                        let displaced_border_row = layout.start_row + layout.height - 1;
                        let _ = write!(
                            &mut buf,
                            "\x1b[{};{}H",
                            displaced_border_row + 1,
                            layout.start_col + 1
                        );
                        buf.extend(std::iter::repeat_n(b' ', layout.width as usize));
                        let _ = write!(
                            &mut buf,
                            "\x1b[{};{}H",
                            indicator_row + 1,
                            layout.start_col + 1
                        );
                        if !self.theme.border_on.is_empty() {
                            buf.extend_from_slice(&self.theme.border_on);
                        }
                        buf.extend_from_slice("╰".as_bytes());
                        let content_width = layout.width.saturating_sub(2);
                        for _ in 0..content_width {
                            buf.extend_from_slice("─".as_bytes());
                        }
                        buf.extend_from_slice("╯".as_bytes());
                        buf.extend_from_slice(b"\x1b[0m");
                    }
                    buf.extend_from_slice(b"\x1b[u"); // restore cursor
                    let _ = stdout.write_all(&buf);
                    let _ = stdout.flush();
                    // Shrink cached height so a later dismiss/clear_popup targets the right row.
                    layout.height -= 1;
                    self.last_layout = Some(layout);
                }
            }
            return true;
        }
        self.feedback = AsyncFeedback::Idle;
        self.dismiss(stdout);
        true
    }

    /// The output that is about to be written ends within a sequence, so
    /// nothing can be erased before the next one.
    pub(crate) fn unfinished_output(&mut self, stdout: &mut dyn Write) {
        if self.ghost.area.is_some() {
            self.bump_output_epoch();
            self.erase_ghost_text(stdout);
        }
    }

    pub fn handle_terminal_output(
        &mut self,
        stdout: &mut dyn Write,
        display_dirty: bool,
        viewport_scrolls: u16,
    ) {
        if display_dirty || viewport_scrolls > 0 {
            self.bump_output_epoch();
            // Before the output moves the cursor.
            self.erase_ghost_text(stdout);
        }

        if viewport_scrolls > 0 {
            self.last_trigger_fingerprint = None;
            // Shell-side viewport scrolls move the parser's cursor_row
            // independently of any overlay-induced scrolling. The cached
            // overlay_scroll_deficit was relative to the pre-scroll cursor
            // position; once the parser tracks the new shell scrolls, the
            // deficit no longer maps to anything meaningful. Drop it so the
            // next popup recomputes from a clean state. The next CPR sync at
            // a prompt boundary would do this anyway, but resetting eagerly
            // avoids one frame of misposition between the scroll and the
            // sync.
            self.overlay_scroll_deficit = 0;
        }

        if display_dirty
            && (self.visible
                || self.last_layout.is_some()
                || !matches!(self.feedback, AsyncFeedback::Idle))
        {
            self.bump_output_epoch();
            self.teardown_popup(stdout, true);
            let cleanup_ticket = self.overlay_write_ticket();
            self.commit_overlay_write(cleanup_ticket);
        }
    }

    /// Drop the cached overlay scroll deficit. Called from the proxy's CPR
    /// dispatch when a response arrives whose coordinates we cannot reconcile
    /// with our cached screen dimensions even after re-querying the terminal
    /// size — at that point the deficit is meaningless and continuing to
    /// accumulate it would push subsequent popups further off the actual
    /// cursor row.
    pub fn invalidate_overlay_scroll_deficit(&mut self) {
        self.overlay_scroll_deficit = 0;
    }

    fn dismiss(&mut self, stdout: &mut dyn Write) {
        self.teardown_popup(stdout, false);
    }

    fn teardown_popup(&mut self, stdout: &mut dyn Write, preserve_trigger_request: bool) {
        self.previews.cancel();
        let detail_layout = self.last_detail_layout.clone();
        if let Some(layout) = self.last_layout.clone() {
            let mut buf = Vec::new();
            self.bump_output_epoch();
            // TODO(phase-N-follow-up): wrap clear_popup_unframed +
            // clear_detail_box in with_overlay_update_frame so the entire
            // teardown lands inside ONE balanced DECSET 2026 pair on
            // Synchronized terminals (see PR #138 "Out of scope" — render_at
            // was scoped to do this; teardown_popup was deliberately deferred).
            clear_popup(&mut buf, &layout, &self.terminal_profile);
            if let Some(ref det) = detail_layout {
                clear_detail_box(&mut buf, det);
            }
            let _ = stdout.write_all(&buf);
            let _ = stdout.flush();
            self.stage_overlay_cleanup(CleanupScope::MainAndDetail);
        } else if let Some(det) = detail_layout {
            // Defensive: detail layout exists without a main popup layout
            // (shouldn't happen, but clean it up if it does).
            let mut buf = Vec::new();
            self.bump_output_epoch();
            clear_detail_box(&mut buf, &det);
            let _ = stdout.write_all(&buf);
            let _ = stdout.flush();
            self.stage_overlay_cleanup(CleanupScope::MainAndDetail);
        } else {
            self.pending_overlay_cleanup = None;
        }
        self.pending_overlay_render = None;
        self.visible = false;
        self.suggestions.clear();
        self.overlay.reset();
        self.reset_detail_debounce_state();
        if !preserve_trigger_request {
            self.trigger_requested = false;
            self.ghost.popup_wanted = false;
        }
        self.debounce_suppressed = false;
        if let Some(handle) = self.dynamic_task.take() {
            handle.abort();
        }
        self.dynamic_rx = None;
        self.dynamic_ctx = None;
        self.feedback = AsyncFeedback::Idle;
        self.pending_failed.clear();
        self.pending_empty_count = 0;
        // Invalidate the idempotency guard so the next trigger (e.g. after
        // ESC-then-retrigger on the same buffer) runs a fresh suggest_sync
        // instead of short-circuiting.
        self.last_trigger_fingerprint = None;
    }

    fn bump_output_epoch(&mut self) {
        self.output_epoch = self.output_epoch.wrapping_add(1);
    }

    /// Compute the accept bytes for the currently-selected suggestion using
    /// an already-locked parser. Caller owns the lock so additional reads
    /// (e.g. for CD chaining prediction) can happen under the same critical
    /// section without a second `parser.lock()` round-trip.
    ///
    /// Returns an [`AcceptLocked`]: `forward` is what the simple-accept path
    /// needs; `cwd`, `cursor`, `screen` and `escaped_replacement` are cheap to
    /// pull from the same `TerminalState` snapshot and are consumed by
    /// `accept_with_chaining` when the selection is a directory.
    ///
    /// Returns `None` when there is nothing to accept: no effective selection
    /// (no navigation and either `tab_accepts_top` is off or the list is
    /// empty — see [`Self::effective_selected`]), or the resolved index is out
    /// of range. With `tab_accepts_top` enabled and a non-empty list, an
    /// un-navigated overlay resolves to the top item (index 0) rather than
    /// short-circuiting.
    fn accept_suggestion_locked(&self, p: &TerminalParser) -> Option<AcceptLocked> {
        let selected_idx = self.effective_selected()?;
        if selected_idx >= self.suggestions.len() {
            return None;
        }
        let selected = &self.suggestions[selected_idx];

        let state = p.state();
        let buffer = state.command_buffer().unwrap_or("");
        let cursor = state.buffer_cursor();
        let ctx = parse_command_context(buffer, cursor);
        let cwd = state.cwd().cloned().unwrap_or_else(|| PathBuf::from("."));
        // Construct the newtypes directly from the parser tuples at the read
        // site so the bare-`u16` window where a row/col (or rows/cols) swap is
        // compiler-undetectable shrinks to a single destructuring line per
        // tuple, rather than four free `u16` locals re-wired later.
        let cursor_pos = {
            let (row, col) = state.cursor_position();
            CursorPos { row, col }
        };
        let screen = {
            let (rows, cols) = state.screen_dimensions();
            ScreenSize { rows, cols }
        };

        // How far the cursor moves back into the inserted text.
        let mut chars_after_cursor = 0;
        let (delete_chars, replacement, command) =
            if selected.kind == gc_suggest::SuggestionKind::History {
                // History: delete the entire buffer up to cursor, then type
                // the full command. Cursor is always at buffer end when
                // popup is visible (arrow keys dismiss), but we use cursor
                // (not buffer.chars().count()) because over-deleting past
                // cursor into the prompt would be worse than leaving
                // trailing chars.
                //
                // Defense-in-depth: clamp cursor to buffer length even
                // though set_command_buffer already clamps, to prevent PTY
                // corruption if an unclamped value ever reaches here.
                let buf_len = buffer.chars().count();
                let safe_cursor = cursor.min(buf_len);
                if safe_cursor != buf_len {
                    tracing::warn!(
                        cursor = safe_cursor,
                        buffer_len = buf_len,
                        "history accept: cursor not at end of buffer — \
                         using cursor position to avoid over-deleting into prompt"
                    );
                }
                (safe_cursor, selected.text.clone(), ctx.command)
            } else {
                // Delete one 0x7F per ON-SCREEN character of the current word, NOT
                // per character of the tokenizer-decoded `current_word`. The raw
                // buffer can hold backslash escapes / an opening quote (e.g.
                // `My\ Folder/` or `'My Fo`) that the tokenizer strips; counting
                // the decoded word would under-delete by exactly those bytes and
                // leave stray chars before the replacement. Compute the span from
                // the raw word start up to the cursor instead.
                let on_screen_word_len = on_screen_word_len(buffer, cursor, ctx.quote_state);
                // The chaining caller reuses the same escaped string (returned
                // below) so the predicted buffer matches what the shell will
                // actually see.
                // Inside an open quote an insert value's own quotes would close
                // it: insert the plain text there.
                let insert_value = selected
                    .insert_value
                    .as_deref()
                    .filter(|_| ctx.quote_state == gc_buffer::QuoteState::None);
                let escaped = match insert_value {
                    Some(value) => {
                        let (before, after) = value
                            .split_once(gc_suggest::CURSOR_PLACEHOLDER)
                            .unwrap_or((value, ""));
                        let after = insertion_text(selected, after, ctx.quote_state)?;
                        chars_after_cursor = after.chars().count();
                        insertion_text(selected, before, ctx.quote_state)? + &after
                    }
                    None => insertion_text(selected, &selected.text, ctx.quote_state)?,
                };
                (on_screen_word_len, escaped, ctx.command)
            };

        // Record accepted completion for frecency scoring.
        // History items are full commands — always keyed without command scope
        // so the key is consistent regardless of buffer parse state.
        let frecency_command = if selected.kind == gc_suggest::SuggestionKind::History {
            None
        } else {
            command.as_deref()
        };
        self.engine
            .record_frecency(frecency_command, selected.kind, &selected.text);

        // One 0x7F (backspace) per CHARACTER — the shell deletes by character, not byte
        let mut bytes = vec![0x7F; delete_chars];
        bytes.extend_from_slice(replacement.as_bytes());
        // Relative moves, so text after the cursor doesn't matter.
        for _ in 0..chars_after_cursor {
            bytes.extend_from_slice(b"\x1b[D");
        }

        Some(AcceptLocked {
            forward: bytes,
            cwd,
            cursor: cursor_pos,
            screen,
            escaped_replacement: replacement,
        })
    }

    fn accept_suggestion(&self, parser: &Arc<Mutex<TerminalParser>>) -> Vec<u8> {
        // Poison handling mirrors Task B in proxy.rs: if the parser
        // mutex is poisoned we can't safely read the buffer, so return
        // empty bytes (caller treats this as "no-op accept"). Failing
        // here must not crash the proxy.
        let p = match parser.lock() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("parser mutex poisoned in accept_suggestion: {e} — dropping accept");
                return Vec::new();
            }
        };
        match self.accept_suggestion_locked(&p) {
            Some(accepted) => accepted.forward,
            None => Vec::new(),
        }
    }

    /// Handle terminal resize while popup is visible.
    /// Dismisses popup instead of re-rendering — after a resize, screen dimensions
    /// change and prior scroll deficit is stale. Popup recomputes on next trigger.
    pub fn handle_resize(&mut self, _parser: &Arc<Mutex<TerminalParser>>, stdout: &mut dyn Write) {
        // Output of the shell can overtake this and keep it from being written.
        // That has to erase the text then.
        let area = self.ghost.area;
        self.erase_ghost_text(stdout);
        self.ghost.area = area;
        self.publish_overlay_areas();
        if self.visible {
            self.dismiss(stdout);
        }
        // Screen dimensions changed — prior scroll deficit is meaningless.
        self.overlay_scroll_deficit = 0;
    }

    /// Abort any in-flight dynamic generator task. Called during proxy
    /// shutdown to prevent orphaned background tasks.
    pub fn abort_dynamic_task(&mut self) {
        if let Some(handle) = self.dynamic_task.take() {
            handle.abort();
        }
        self.feedback = AsyncFeedback::Idle;
        self.pending_failed.clear();
        self.pending_empty_count = 0;
    }

    /// Abort any in-flight dynamic generator task and clear the spawn-time
    /// context snapshot. Used by the keystroke-cancel arm of the bounded-block
    /// debounce path: the rx was already dropped, so without aborting the task
    /// here it would burn CPU/IO and its eventual results would be silently
    /// discarded by `try_merge_dynamic` (rx is None).
    pub fn abort_dynamic_task_and_clear_ctx(&mut self) {
        if let Some(handle) = self.dynamic_task.take() {
            handle.abort();
        }
        self.dynamic_ctx = None;
        self.dynamic_rx = None;
        self.feedback = AsyncFeedback::Idle;
        self.pending_failed.clear();
        self.pending_empty_count = 0;
    }

    /// Flush unsaved frecency records to disk. Call on proxy shutdown.
    pub fn flush_frecency(&self) {
        self.engine.flush_frecency();
    }
}

fn lock_crashed(crashed: &Mutex<Vec<ProviderTag>>) -> std::sync::MutexGuard<'_, Vec<ProviderTag>> {
    crashed.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keep a provider that panicked from running again, and return the error to
/// report for this run.
fn turn_off(crashed: &Mutex<Vec<ProviderTag>>, tag: ProviderTag) -> anyhow::Error {
    tracing::error!(provider = %tag, "provider crashed; turned off for this session");
    lock_crashed(crashed).push(tag);
    anyhow::anyhow!("crashed; turned off for this session")
}

/// Terminal cursor location (row, col), read under the parser lock.
///
/// A distinct newtype from [`ScreenSize`] so the two `(u16, u16)` pairs in
/// [`AcceptLocked`] can't be silently transposed at the call site — the
/// compiler rejects passing a cursor where a screen size is expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CursorPos {
    row: u16,
    col: u16,
}

/// Terminal screen dimensions (rows, cols), read under the parser lock.
///
/// A distinct newtype from [`CursorPos`]; see that type's docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScreenSize {
    rows: u16,
    cols: u16,
}

/// Return value of `accept_suggestion_locked`.
///
/// - `forward`: the bytes to forward to the PTY — what the plain-accept path
///   needs.
/// - `cwd`, `cursor`, `screen`: terminal geometry and working directory read
///   under the same parser lock. Only consumed by the CD-chaining path in
///   `accept_with_chaining`; the plain accept path discards them.
/// - `escaped_replacement`: the (possibly-escaped) replacement text. Sharing
///   it here is what keeps the predicted post-accept buffer aligned with the
///   bytes the shell actually receives — re-escaping it in the chaining caller
///   would risk drift between the two sites.
struct AcceptLocked {
    forward: Vec<u8>,
    cwd: PathBuf,
    cursor: CursorPos,
    screen: ScreenSize,
    escaped_replacement: String,
}

/// What to type into the shell for `text`, the suggestion's text or a part of
/// it. `None` when it can't be typed safely. Every insertion of a suggestion
/// other than a history line must go through here.
///
/// File names, git refs and tool output are data, often from a repository
/// somebody else wrote, and must not run a command when the line is entered:
///
/// - A control character is refused, whatever the source. The line editor acts
///   on it at once (a carriage return runs the line), escaped or not.
/// - Paths and git refs are escaped. Git allows `;`, `&`, `|`, `$` and
///   backquotes in a branch name.
/// - Values from generators and native providers are escaped only when they
///   hold a character that can start a command or an expansion. Otherwise they
///   stay as they are, since a generator may quote its own values. The whole
///   value decides, so that every part of it is treated the same.
///
/// Text from specs is the spec author's own and may be shell syntax.
fn insertion_text(
    suggestion: &Suggestion,
    text: &str,
    quote: gc_buffer::QuoteState,
) -> Option<String> {
    use gc_suggest::{SuggestionKind, SuggestionSource};

    if text.chars().any(char::is_control) {
        tracing::debug!("suggestion contains a control character: not inserted");
        return None;
    }
    let escape = match suggestion.kind {
        SuggestionKind::FilePath
        | SuggestionKind::Directory
        | SuggestionKind::GitBranch
        | SuggestionKind::GitTag
        | SuggestionKind::GitRemote => true,
        _ => {
            matches!(
                suggestion.source,
                SuggestionSource::Script | SuggestionSource::Provider
            ) && [Some(&suggestion.text), suggestion.insert_value.as_ref()]
                .into_iter()
                .flatten()
                .any(|value| value.contains([';', '&', '|', '<', '>', '(', ')', '$', '`']))
        }
    };
    Some(if escape {
        shell_escape_for_context(text, quote)
    } else {
        text.to_string()
    })
}

/// Quote-context-aware shell escape for filesystem path insertions.
///
/// The shell parses words differently depending on quote state: unquoted
/// words split on whitespace and interpret `*?[]{}~$`<>|&;()#!`, single quotes
/// only end on the next `'`, and double quotes interpret `$\`"\\`. Without
/// matching the user's current quote state, accepting a path with spaces
/// silently corrupts the next command line.
///
/// The escape is conservative — in unquoted context every word-splitting or
/// expansion-triggering metacharacter is backslashed. Within single quotes
/// only an embedded apostrophe needs the close-reopen dance (`'\''`). Within
/// double quotes the four-character set `"`, `\`, `$`, `` ` `` is escaped;
/// everything else (including spaces and globs) is literal.
///
/// Tilde is a special case in the unquoted arm: a **leading** `~` must be left
/// bare so tilde expansion (`~` -> `$HOME`, `~user` -> that user's home) still
/// fires — the filesystem provider preserves a leading `~/` in suggestion text
/// (e.g. `cd ~/Doc` -> `~/Documents/`), and `\~` is a literal tilde that the
/// shell will not expand. A `~` anywhere else in the word is not subject to
/// expansion, so it is escaped like any other safe-by-default char would be if
/// it were special — kept here for parity with the historical behavior.
fn shell_escape_for_context(text: &str, quote: gc_buffer::QuoteState) -> String {
    match quote {
        gc_buffer::QuoteState::None => {
            // `~` is intentionally absent: a leading `~` must stay unescaped for
            // tilde expansion (see fn docs); a non-leading `~` is escaped via the
            // index check below.
            let needs_escape = |c: char| {
                matches!(
                    c,
                    ' ' | '\t'
                        | '\n'
                        | ';'
                        | '&'
                        | '|'
                        | '<'
                        | '>'
                        | '('
                        | ')'
                        | '$'
                        | '`'
                        | '\\'
                        | '"'
                        | '\''
                        | '*'
                        | '?'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '#'
                        | '!'
                )
            };
            let mut out = String::with_capacity(text.len() + 4);
            for (i, ch) in text.chars().enumerate() {
                // Escape a `~` only when it is NOT the first character of the
                // token — only a leading `~` triggers tilde expansion.
                if needs_escape(ch) || (ch == '~' && i != 0) {
                    out.push('\\');
                }
                out.push(ch);
            }
            out
        }
        gc_buffer::QuoteState::SingleQuoted => text.replace('\'', r"'\''"),
        gc_buffer::QuoteState::DoubleQuoted => {
            let mut out = String::with_capacity(text.len() + 4);
            for ch in text.chars() {
                if matches!(ch, '"' | '\\' | '$' | '`') {
                    out.push('\\');
                }
                out.push(ch);
            }
            out
        }
    }
}

/// Byte offset where the word the cursor sits in *begins* in the **raw**
/// buffer, including any opening quote and backslash escapes.
///
/// The tokenizer (`parse_command_context`) decodes words — it drops the
/// backslashes of `My\ Folder/` and the opening `'` of `'My Fo`. Counting
/// backspaces from the *decoded* `current_word` length therefore under-deletes
/// the on-screen word by exactly the number of escape/quote bytes, leaving
/// stray characters before the replacement. The accept path needs the RAW
/// on-screen span instead, so it walks the raw prefix and records where the
/// current word started.
///
/// `byte_cursor` is a byte offset into `buffer` (already converted from the
/// char cursor by the caller). The returned offset is `<= byte_cursor`. When
/// the cursor sits at a word boundary (trailing space / empty current word)
/// the returned offset equals `byte_cursor`, so the on-screen span is empty —
/// matching the tokenizer's empty `current_word`.
///
/// This mirrors the tokenizer's unquoted word-boundary rules (split on ASCII
/// whitespace and on the pipe/redirect/control operators; `\` escapes the next
/// char; `'` / `"` open quote spans that suppress boundaries). It only needs
/// to be correct for the prefix up to the cursor, which is all the accept path
/// inspects.
fn current_word_raw_start(buffer: &str, byte_cursor: usize) -> usize {
    let prefix = &buffer[..byte_cursor.min(buffer.len())];
    // Byte offset where the in-progress word started; `None` while between
    // words (i.e. cursor would have an empty current_word here).
    let mut word_start: Option<usize> = None;
    let mut quote = gc_buffer::QuoteState::None;
    let mut iter = prefix.char_indices().peekable();

    while let Some((idx, ch)) = iter.next() {
        match quote {
            gc_buffer::QuoteState::SingleQuoted => {
                if ch == '\'' {
                    quote = gc_buffer::QuoteState::None;
                }
                // Stays in the current word either way.
            }
            gc_buffer::QuoteState::DoubleQuoted => {
                if ch == '"' {
                    quote = gc_buffer::QuoteState::None;
                } else if ch == '\\' {
                    // Backslash + next char are both part of the word.
                    iter.next();
                }
            }
            gc_buffer::QuoteState::None => {
                if ch == '\\' {
                    // Escaped char joins (or starts) the current word.
                    if word_start.is_none() {
                        word_start = Some(idx);
                    }
                    iter.next();
                } else if ch == '\'' {
                    if word_start.is_none() {
                        word_start = Some(idx);
                    }
                    quote = gc_buffer::QuoteState::SingleQuoted;
                } else if ch == '"' {
                    if word_start.is_none() {
                        word_start = Some(idx);
                    }
                    quote = gc_buffer::QuoteState::DoubleQuoted;
                } else if ch.is_ascii_whitespace() || matches!(ch, '|' | '&' | ';' | '<' | '>') {
                    // Word boundary — the next word (if any) starts later.
                    // `(`/`)` are intentionally NOT boundaries: the tokenizer
                    // keeps unquoted parens inside `current_word` (only `$(...)`
                    // is consumed specially), so treating them as boundaries
                    // here would split the word earlier than the tokenizer and
                    // under-delete a path containing a paren.
                    word_start = None;
                } else if word_start.is_none() {
                    word_start = Some(idx);
                }
            }
        }
    }

    let start = word_start.unwrap_or(byte_cursor);
    // Of `--color=al` only the value is the current word.
    start + gc_buffer::attached_value_start(&prefix[start.min(prefix.len())..]).unwrap_or(0)
}

/// Byte offset where the accept path should **begin deleting** (and insert the
/// replacement), given the raw word start and the cursor's quote context.
///
/// In an unquoted context this is just `raw_word_start` — the whole on-screen
/// word is replaced. But when the cursor sits inside an *open* single/double
/// quote, the opening quote is structural: `shell_escape_for_context` emits bare
/// text for the quoted arms precisely because it assumes the surrounding quote
/// survives (it does not re-emit one). If we deleted back through the opening
/// quote and inserted that bare text, the quote would vanish and the now-
/// unquoted spaces/metacharacters would word-split the line (regression fixed
/// here: `cat 'My` accepting `My Folder/file.txt` previously produced
/// `cat My Folder/file.txt`). So in a quoted context we stop the delete span
/// *after* the unmatched opening quote, preserving it.
///
/// The opening quote is found by re-walking the raw word span `[raw_word_start,
/// byte_cursor)` and tracking which quote char opened the span that is still
/// open at the cursor — it is not always `buffer[raw_word_start]` (e.g.
/// `foo'My Fo`, where the word starts at `foo` and the quote opens mid-word).
/// `quote` is the tokenizer's quote state at the cursor; when it is
/// `QuoteState::None` no quote is preserved.
fn current_word_delete_start(
    buffer: &str,
    raw_word_start: usize,
    byte_cursor: usize,
    quote: gc_buffer::QuoteState,
) -> usize {
    if quote == gc_buffer::QuoteState::None {
        return raw_word_start;
    }
    // Re-walk the word span to locate the unmatched opening quote whose span is
    // still open at the cursor. The delete span starts just past it so the
    // structural quote survives the accept.
    let end = byte_cursor.min(buffer.len());
    let span = &buffer[raw_word_start..end];
    let mut state = gc_buffer::QuoteState::None;
    // Byte offset (absolute into `buffer`) of the currently-open quote char.
    let mut open_quote_at: Option<usize> = None;
    let mut iter = span.char_indices().peekable();
    while let Some((rel, ch)) = iter.next() {
        let idx = raw_word_start + rel;
        match state {
            gc_buffer::QuoteState::SingleQuoted => {
                if ch == '\'' {
                    state = gc_buffer::QuoteState::None;
                    open_quote_at = None;
                }
            }
            gc_buffer::QuoteState::DoubleQuoted => {
                if ch == '"' {
                    state = gc_buffer::QuoteState::None;
                    open_quote_at = None;
                } else if ch == '\\' {
                    iter.next();
                }
            }
            gc_buffer::QuoteState::None => {
                if ch == '\\' {
                    iter.next();
                } else if ch == '\'' {
                    state = gc_buffer::QuoteState::SingleQuoted;
                    open_quote_at = Some(idx);
                } else if ch == '"' {
                    state = gc_buffer::QuoteState::DoubleQuoted;
                    open_quote_at = Some(idx);
                }
            }
        }
    }
    match open_quote_at {
        // Preserve the opening quote: start deleting at the byte AFTER it.
        Some(q) => q + buffer[q..].chars().next().map_or(1, char::len_utf8),
        // Defensive: tokenizer reported a quote state but the walk found no open
        // quote in the word span (should not happen). Fall back to deleting the
        // whole raw word rather than risk leaving a stray fragment.
        None => raw_word_start,
    }
}

/// Number of characters to delete to clear the word before the cursor.
fn on_screen_word_len(buffer: &str, cursor: usize, quote: gc_buffer::QuoteState) -> usize {
    let byte_cursor = char_to_byte_offset(buffer, cursor);
    let raw_word_start = current_word_raw_start(buffer, byte_cursor);
    // In a quoted context the raw word start points at the opening quote, but
    // that quote is structural and must survive the accept — the quoted escape
    // arms emit bare text assuming it does. Stop the delete span after the
    // opening quote so it is preserved; the unquoted case deletes the whole raw
    // word unchanged.
    let delete_start = current_word_delete_start(buffer, raw_word_start, byte_cursor, quote);
    buffer[delete_start..byte_cursor].chars().count()
}

/// Bytes that replace the word before the cursor with `text`, which must come
/// from [`insertion_text`].
fn replace_word_bytes(
    buffer: &str,
    cursor: usize,
    quote: gc_buffer::QuoteState,
    text: &str,
) -> Vec<u8> {
    let mut bytes = vec![0x7F; on_screen_word_len(buffer, cursor, quote)];
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

/// Bytes that extend the typed word to the longest prefix shared by every
/// suggestion that starts with it. `None` when there is nothing to add, or
/// when the prefix can't be typed safely.
///
/// Fuzzy matches that don't start with the word are left out: they would
/// shorten the shared prefix to nothing. So is history, which replaces the
/// whole line rather than the word.
fn common_prefix_insertion(
    suggestions: &[Suggestion],
    state: &gc_parser::TerminalState,
) -> Option<Vec<u8>> {
    let buffer = state.command_buffer().unwrap_or("");
    let cursor = state.buffer_cursor();
    let ctx = parse_command_context(buffer, cursor);
    let word = ctx.current_word.as_str();

    let starting_with = |same: fn(char, char) -> bool| -> Vec<&Suggestion> {
        suggestions
            .iter()
            .filter(|s| s.kind != gc_suggest::SuggestionKind::History)
            .filter(|s| {
                let mut text = s.text.chars();
                word.chars()
                    .all(|w| text.next().is_some_and(|t| same(w, t)))
            })
            .collect()
    };
    let mut matching = starting_with(|w, t| w == t);
    if matching.is_empty() {
        matching = starting_with(|w, t| w.eq_ignore_ascii_case(&t));
    }

    let (first, rest) = matching.split_first()?;
    let mut prefix = first.text.as_str();
    for s in rest {
        let shared: usize = prefix
            .chars()
            .zip(s.text.chars())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum();
        prefix = &prefix[..shared];
    }
    if prefix.chars().count() <= word.chars().count() {
        return None;
    }
    // Escape the prefix if any of the suggestions it could turn into would be.
    let mut insertion = prefix.to_string();
    for s in &matching {
        let text = insertion_text(s, prefix, ctx.quote_state)?;
        if text != prefix {
            insertion = text;
        }
    }
    Some(replace_word_bytes(
        buffer,
        cursor,
        ctx.quote_state,
        &insertion,
    ))
}

/// What accepting `suggestion` adds to `line`, if it only adds something.
fn continuation(suggestion: &Suggestion, line: &str) -> Option<String> {
    let rest = if suggestion.kind == gc_suggest::SuggestionKind::History {
        suggestion.text.strip_prefix(line)?.to_owned()
    } else if suggestion.insert_value.is_some() {
        // It may move the cursor, and doesn't look like the suggestion.
        return None;
    } else {
        let quote = parse_command_context(line, line.chars().count()).quote_state;
        let start = current_word_raw_start(line, line.len());
        let start = current_word_delete_start(line, start, line.len(), quote);
        let text = insertion_text(suggestion, &suggestion.text, quote)?;
        text.strip_prefix(&line[start..])?.to_owned()
    };
    (!rest.trim().is_empty() && !rest.contains(char::is_control)).then_some(rest)
}

/// Bytes that type the next word of `suggestion`, replacing what is typed when
/// the suggestion doesn't continue it (a fuzzy match). `None` when it is
/// already typed in full or can't be typed safely; empty when a history line
/// goes on with a control character, which is never sent.
fn next_word_insertion(
    suggestion: &Suggestion,
    state: &gc_parser::TerminalState,
) -> Option<Vec<u8>> {
    let buffer = state.command_buffer().unwrap_or("");
    let cursor = state.buffer_cursor();
    let ctx = parse_command_context(buffer, cursor);
    let is_history = suggestion.kind == gc_suggest::SuggestionKind::History;
    let typed = if is_history {
        &buffer[..char_to_byte_offset(buffer, cursor)]
    } else {
        ctx.current_word.as_str()
    };
    let text = suggestion.text.as_str();
    let done = if text.starts_with(typed) {
        typed.len()
    } else {
        0
    };
    if done == text.len() {
        return None;
    }
    let mut end = done + next_word_len(&text[done..]);
    if is_history {
        if let Some(control) = text[done..end].find(char::is_control) {
            end = done + control;
        }
        if end == done {
            return Some(Vec::new());
        }
        let deletes = if done > 0 { 0 } else { typed.chars().count() };
        let mut bytes = vec![0x7F; deletes];
        bytes.extend_from_slice(&text.as_bytes()[done..end]);
        return Some(bytes);
    }
    let insertion = insertion_text(suggestion, &text[..end], ctx.quote_state)?;
    Some(replace_word_bytes(
        buffer,
        cursor,
        ctx.quote_state,
        &insertion,
    ))
}

/// Length in bytes of the first word of `text`: leading punctuation and
/// spaces, a run of letters, digits and `_`, and the `/` or `=` right after it
/// (so that a path advances one directory at a time).
fn next_word_len(text: &str) -> usize {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let start = text.find(is_word).unwrap_or(text.len());
    let end = text[start..]
        .find(|c| !is_word(c))
        .map_or(text.len(), |n| start + n);
    match text.as_bytes().get(end) {
        Some(b'/' | b'=') => end + 1,
        _ => end,
    }
}

const DEFAULT_TRIGGER_CHARS: &[char] = &[' ', '/', '-', '.'];

/// Default generator timeout applied when [`InputHandler::with_suggest_config`]
/// is never called (primarily in tests). Production proxy always passes the
/// value resolved from `gc_config::SuggestConfig::generator_timeout_ms`.
pub const DEFAULT_GENERATOR_TIMEOUT_MS: u64 = 5000;

type TriggerFingerprint = (u64, usize, u64);

/// Compute a lightweight fingerprint of the current command-line buffer for
/// the trigger-idempotency guard on `InputHandler::last_trigger_fingerprint`.
/// Collision resistance doesn't need to be cryptographic — a same-content
/// match just short-circuits `trigger()` (saving work and avoiding the
/// stale-dismiss bug); a false collision would at worst miss one re-render,
/// which the next real buffer edit or environment update fixes.
fn buffer_fingerprint(
    buffer: &str,
    cursor: usize,
    shell_env: Option<&std::collections::HashMap<String, String>>,
) -> TriggerFingerprint {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    buffer.hash(&mut hasher);
    let env_hash = shell_env
        .map(gc_suggest::cache::hash_env)
        .unwrap_or(u64::MAX);
    (hasher.finish(), cursor, env_hash)
}

/// Build the env-var snapshot handed to providers as `ProviderCtx.env`.
///
/// Extracted as a pure helper so the `!provider_generators.is_empty()`
/// branching logic inside `spawn_generators`'s `tokio::spawn` block is
/// testable without standing up a full PTY event loop. The snapshot is
/// produced once per resolution pass (not per-provider) and handed
/// through as an `Arc`, which the caller wraps — this helper only owns
/// the "scan env or skip" decision.
///
/// When `has_providers` is false, returns an empty map: skips the
/// `std::env::vars().collect()` walk on the keystroke hot path for
/// script-only specs (no current provider reads `ctx.env`, so the
/// collected map would be dead weight). When true, snapshots the full
/// process env so providers observe a consistent view even if the
/// shell mutates `$PATH` between their spawns.
fn build_env_snapshot(
    has_providers: bool,
    shell_env: Option<&HashMap<String, String>>,
) -> std::collections::HashMap<String, String> {
    if has_providers {
        shell_env
            .cloned()
            .unwrap_or_else(|| std::env::vars().collect())
    } else {
        std::collections::HashMap::new()
    }
}

fn generator_depends_on_current_word(gen: &gc_suggest::specs::GeneratorSpec) -> bool {
    use gc_suggest::specs::JsRuntimeKind;

    if gen
        .script_template
        .as_ref()
        .is_some_and(|tpl| tpl.iter().any(|part| part.contains("{current_token}")))
    {
        return true;
    }

    // Pin the dependency only for the shapes that actually read the live
    // current_word. Custom and ScriptFunction get the raw tokens via
    // `ctx`; TokenOnly bodies receive `tokens`, `currentToken`, and
    // `previousToken` as the only globals (see
    // `install_token_only_globals`), so their suggestions go stale the
    // moment the user types another character. PostProcess bodies get
    // Fig's `tokens` (ending in current_word) only as their optional
    // second argument: a body that declares it pins, one that declares
    // only `out` sees nothing but stdout and must not. The flag is
    // derived once at spec load, not per keystroke.
    gen.requires_js
        && gen.js_runtime.as_ref().is_some_and(|rt| match rt.kind {
            JsRuntimeKind::Custom | JsRuntimeKind::ScriptFunction | JsRuntimeKind::TokenOnly => {
                true
            }
            JsRuntimeKind::PostProcess => rt.post_process_reads_tokens,
        })
}

fn is_aws_sdk_fallback_generator(gen: &gc_suggest::specs::GeneratorSpec) -> bool {
    gen.generator_type.as_deref() == Some(gc_suggest::providers::ProviderKind::AwsSdk.type_str())
        && (gen.script.as_ref().is_some_and(|script| !script.is_empty())
            || gen
                .script_template
                .as_ref()
                .is_some_and(|template| !template.is_empty()))
}

/// Let changed files reported by git take the place of plain rows with the
/// same text, from the file listing or another generator: they carry the
/// status and rank first. Returns the results that are left to add.
fn adopt_changed_files(existing: &mut [Suggestion], incoming: Vec<Suggestion>) -> Vec<Suggestion> {
    let (changed, mut rest): (Vec<_>, Vec<_>) = incoming
        .into_iter()
        .partition(|s| s.source == gc_suggest::SuggestionSource::Git && s.file_status.is_some());
    if changed.is_empty() {
        return rest;
    }
    let mut changed: std::collections::BTreeMap<String, Suggestion> =
        changed.into_iter().map(|s| (s.text.clone(), s)).collect();
    for row in existing.iter_mut().chain(rest.iter_mut()) {
        if row.source == gc_suggest::SuggestionSource::History {
            continue;
        }
        if let Some(file) = changed.remove(&row.text) {
            *row = file;
        }
    }
    rest.extend(changed.into_values());
    rest
}

/// Two borrowed `HashSet<&str>`s (existing + per-batch) — keeping references
/// rather than owned `String` keys avoids the `s.text.clone()` per dupe check
/// that the previous owned-HashSet version paid on every dynamic merge.
fn merge_dedup_against(existing: &[Suggestion], incoming: Vec<Suggestion>) -> Vec<Suggestion> {
    let keep: Vec<bool> = {
        let existing_set: HashSet<&str> = existing.iter().map(|s| s.text.as_str()).collect();
        let mut batch_seen: HashSet<&str> = HashSet::with_capacity(incoming.len());
        incoming
            .iter()
            .map(|s| !existing_set.contains(s.text.as_str()) && batch_seen.insert(s.text.as_str()))
            .collect()
    };
    incoming
        .into_iter()
        .zip(keep)
        .filter_map(|(s, k)| if k { Some(s) } else { None })
        .collect()
}

#[cfg(test)]
/// Check if a printable character should trigger suggestions (using defaults).
fn should_trigger_on_char(c: char) -> bool {
    DEFAULT_TRIGGER_CHARS.contains(&c)
}

/// Convert a KeyEvent back to raw bytes for forwarding to PTY.
pub fn key_to_bytes(key: &KeyEvent) -> Vec<u8> {
    match key {
        KeyEvent::Tab => vec![0x09],
        KeyEvent::Enter => vec![0x0D],
        KeyEvent::Escape => vec![0x1B],
        KeyEvent::ArrowUp => vec![0x1B, b'[', b'A'],
        KeyEvent::ArrowDown => vec![0x1B, b'[', b'B'],
        KeyEvent::ArrowRight => vec![0x1B, b'[', b'C'],
        KeyEvent::ArrowLeft => vec![0x1B, b'[', b'D'],
        KeyEvent::ArrowUpSs3 => vec![0x1B, b'O', b'A'],
        KeyEvent::ArrowDownSs3 => vec![0x1B, b'O', b'B'],
        KeyEvent::ArrowRightSs3 => vec![0x1B, b'O', b'C'],
        KeyEvent::ArrowLeftSs3 => vec![0x1B, b'O', b'D'],
        KeyEvent::PageUp => vec![0x1B, b'[', b'5', b'~'],
        KeyEvent::PageDown => vec![0x1B, b'[', b'6', b'~'],
        KeyEvent::Home => vec![0x1B, b'[', b'H'],
        KeyEvent::HomeCsiTilde => vec![0x1B, b'[', b'1', b'~'],
        KeyEvent::HomeCsi7Tilde => vec![0x1B, b'[', b'7', b'~'],
        KeyEvent::HomeSs3 => vec![0x1B, b'O', b'H'],
        KeyEvent::End => vec![0x1B, b'[', b'F'],
        KeyEvent::EndCsiTilde => vec![0x1B, b'[', b'4', b'~'],
        KeyEvent::EndCsi8Tilde => vec![0x1B, b'[', b'8', b'~'],
        KeyEvent::EndSs3 => vec![0x1B, b'O', b'F'],
        KeyEvent::CtrlSpace => vec![0x00],
        KeyEvent::CtrlSlash => vec![0x1F],
        KeyEvent::Backspace => vec![0x7F],
        KeyEvent::Ctrl(c) => {
            if !c.is_ascii_lowercase() {
                tracing::error!(char = ?c, "Ctrl(char) contains non-lowercase ASCII — skipping");
                return Vec::new();
            }
            vec![*c as u8 - 0x60]
        }
        KeyEvent::Printable(c) => {
            let mut buf = [0u8; 4];
            c.encode_utf8(&mut buf).as_bytes().to_vec()
        }
        KeyEvent::CursorPositionReport(_, _) => Vec::new(), // intercepted in proxy
        KeyEvent::Chord(_, bytes)
        | KeyEvent::BackgroundReport(bytes)
        | KeyEvent::ColorSchemeReport(bytes)
        | KeyEvent::Raw(bytes) => bytes.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gc_overlay::types::DEFAULT_MAX_VISIBLE;
    use gc_suggest::{SuggestionKind, SuggestionSource};

    #[test]
    fn test_should_trigger_on_space() {
        assert!(should_trigger_on_char(' '));
    }

    #[test]
    fn test_should_trigger_on_slash() {
        assert!(should_trigger_on_char('/'));
    }

    #[test]
    fn test_should_trigger_on_dash() {
        assert!(should_trigger_on_char('-'));
    }

    #[test]
    fn test_should_trigger_on_dot() {
        assert!(should_trigger_on_char('.'));
    }

    #[test]
    fn test_should_not_trigger_on_alpha() {
        assert!(!should_trigger_on_char('a'));
        assert!(!should_trigger_on_char('Z'));
    }

    #[test]
    fn test_key_to_bytes_tab() {
        assert_eq!(key_to_bytes(&KeyEvent::Tab), vec![0x09]);
    }

    #[test]
    fn test_key_to_bytes_arrow_up() {
        assert_eq!(key_to_bytes(&KeyEvent::ArrowUp), vec![0x1B, b'[', b'A']);
    }

    /// Regression: the proxy used to decode SS3 arrows and re-emit them as CSI,
    /// so a program that had enabled DECCKM (`less`, `man`, anything using
    /// terminfo `kcud1`) received an encoding it never asked for.
    #[test]
    fn test_key_to_bytes_ss3_arrows_stay_ss3() {
        assert_eq!(key_to_bytes(&KeyEvent::ArrowUpSs3), b"\x1BOA");
        assert_eq!(key_to_bytes(&KeyEvent::ArrowDownSs3), b"\x1BOB");
        assert_eq!(key_to_bytes(&KeyEvent::ArrowRightSs3), b"\x1BOC");
        assert_eq!(key_to_bytes(&KeyEvent::ArrowLeftSs3), b"\x1BOD");
    }

    #[test]
    fn test_arrow_encoding_round_trips_through_decode_encode() {
        for seq in [
            &b"\x1B[A"[..],
            b"\x1B[B",
            b"\x1B[C",
            b"\x1B[D",
            b"\x1BOA",
            b"\x1BOB",
            b"\x1BOC",
            b"\x1BOD",
        ] {
            let events = crate::input::parse_keys(seq);
            assert_eq!(events.len(), 1, "{seq:?} did not parse to one key");
            assert_eq!(
                key_to_bytes(&events[0]),
                seq,
                "{seq:?} was re-encoded as a different sequence"
            );
        }
    }

    #[test]
    fn test_key_to_bytes_page_up_round_trip() {
        assert_eq!(key_to_bytes(&KeyEvent::PageUp), b"\x1B[5~");
    }

    #[test]
    fn test_key_to_bytes_page_down_round_trip() {
        assert_eq!(key_to_bytes(&KeyEvent::PageDown), b"\x1B[6~");
    }

    #[test]
    fn test_key_to_bytes_home_round_trip() {
        assert_eq!(key_to_bytes(&KeyEvent::Home), b"\x1B[H");
        assert_eq!(key_to_bytes(&KeyEvent::HomeCsiTilde), b"\x1B[1~");
        assert_eq!(key_to_bytes(&KeyEvent::HomeCsi7Tilde), b"\x1B[7~");
        assert_eq!(key_to_bytes(&KeyEvent::HomeSs3), b"\x1BOH");
    }

    #[test]
    fn test_key_to_bytes_end_round_trip() {
        assert_eq!(key_to_bytes(&KeyEvent::End), b"\x1B[F");
        assert_eq!(key_to_bytes(&KeyEvent::EndCsiTilde), b"\x1B[4~");
        assert_eq!(key_to_bytes(&KeyEvent::EndCsi8Tilde), b"\x1B[8~");
        assert_eq!(key_to_bytes(&KeyEvent::EndSs3), b"\x1BOF");
    }

    #[test]
    fn test_key_to_bytes_printable() {
        assert_eq!(key_to_bytes(&KeyEvent::Printable('x')), vec![b'x']);
    }

    #[test]
    fn test_key_to_bytes_raw() {
        let raw = vec![0x1B, b'[', b'1', b';', b'5', b'C'];
        assert_eq!(key_to_bytes(&KeyEvent::Raw(raw.clone())), raw);
    }

    #[test]
    fn test_key_to_bytes_roundtrip() {
        let keys = vec![
            KeyEvent::Tab,
            KeyEvent::Enter,
            KeyEvent::Escape,
            KeyEvent::ArrowUp,
            KeyEvent::ArrowDown,
            KeyEvent::ArrowLeft,
            KeyEvent::ArrowRight,
            KeyEvent::ArrowUpSs3,
            KeyEvent::ArrowDownSs3,
            KeyEvent::ArrowLeftSs3,
            KeyEvent::ArrowRightSs3,
            KeyEvent::PageUp,
            KeyEvent::PageDown,
            KeyEvent::Home,
            KeyEvent::HomeCsiTilde,
            KeyEvent::HomeCsi7Tilde,
            KeyEvent::HomeSs3,
            KeyEvent::End,
            KeyEvent::EndCsiTilde,
            KeyEvent::EndCsi8Tilde,
            KeyEvent::EndSs3,
            KeyEvent::CtrlSpace,
            KeyEvent::CtrlSlash,
            KeyEvent::Backspace,
            KeyEvent::Printable('a'),
            KeyEvent::Raw(vec![0xFF]),
            KeyEvent::Ctrl('a'),
            KeyEvent::Ctrl('d'),
            KeyEvent::Ctrl('z'),
        ];
        for key in keys {
            let bytes = key_to_bytes(&key);
            assert!(!bytes.is_empty(), "key_to_bytes({:?}) was empty", key);
        }
    }

    #[test]
    fn test_key_to_bytes_ctrl() {
        assert_eq!(key_to_bytes(&KeyEvent::Ctrl('a')), vec![0x01]);
        assert_eq!(key_to_bytes(&KeyEvent::Ctrl('d')), vec![0x04]);
        assert_eq!(key_to_bytes(&KeyEvent::Ctrl('z')), vec![0x1A]);
    }

    #[test]
    fn test_try_merge_dynamic_empty_query_sorts_branches_before_history_and_files() {
        // Regression: on `git checkout <TAB>` the sync pass returns
        // [filesystem files, history], the popup paints, and then async git
        // branches arrive. Previously the empty-query branch of
        // `try_merge_dynamic` skipped sorting entirely and just `extend`-ed,
        // which left branches stranded BELOW the earlier rows. Branches must
        // sort to the top by effective priority.
        use gc_suggest::SuggestionKind;

        let mut handler = make_visible_handler(vec![
            Suggestion {
                text: "Makefile".to_string(),
                kind: SuggestionKind::FilePath,
                source: SuggestionSource::Filesystem,
                ..Default::default()
            },
            Suggestion {
                text: "git checkout demo".to_string(),
                kind: SuggestionKind::History,
                source: SuggestionSource::History,
                ..Default::default()
            },
        ]);

        // Prime the snapshot so the staleness check against a freshly-parsed
        // empty buffer passes (both ends resolve to command=None, args=[], word_index=0).
        let base_ctx = gc_buffer::parse_command_context("", 0);
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(&base_ctx, false));

        let (tx, rx) = mpsc::channel::<DynamicResult>(1);
        tx.try_send(DynamicResult::Loaded {
            provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Branches),
            suggestions: vec![
                Suggestion {
                    text: "main".to_string(),
                    kind: SuggestionKind::GitBranch,
                    source: SuggestionSource::Git,
                    ..Default::default()
                },
                Suggestion {
                    text: "v1.0".to_string(),
                    kind: SuggestionKind::GitTag,
                    source: SuggestionSource::Git,
                    ..Default::default()
                },
            ],
        })
        .unwrap();
        drop(tx);
        handler.dynamic_rx = Some(rx);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let merged = handler.try_merge_dynamic(&parser, &mut buf);

        assert!(merged, "merge should have happened");
        let kinds: Vec<SuggestionKind> = handler.suggestions.iter().map(|s| s.kind).collect();
        assert_eq!(
            kinds,
            vec![
                SuggestionKind::GitBranch,
                SuggestionKind::GitTag,
                SuggestionKind::FilePath,
                SuggestionKind::History,
            ],
            "branches and tags must land above files and history on empty query: {:?}",
            handler.suggestions,
        );
    }

    #[test]
    fn test_try_merge_dynamic_empty_query_stable_tiebreak_by_text() {
        // When two dynamic arrivals share the same effective priority (e.g. two
        // `GitBranch` entries), the comparator falls through to
        // `then_with(|| a.text.cmp(&b.text))` so the popup order is
        // alphabetic rather than channel-arrival order. Locks in both tiers
        // of the comparator: kind-priority first, text second.
        use gc_suggest::SuggestionKind;

        let mut handler = make_visible_handler(vec![Suggestion {
            text: "Makefile".to_string(),
            kind: SuggestionKind::FilePath,
            source: SuggestionSource::Filesystem,
            ..Default::default()
        }]);

        let base_ctx = gc_buffer::parse_command_context("", 0);
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(&base_ctx, false));

        let (tx, rx) = mpsc::channel::<DynamicResult>(1);
        tx.try_send(DynamicResult::Loaded {
            provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Branches),
            suggestions: vec![
                Suggestion {
                    text: "zeta".to_string(),
                    kind: SuggestionKind::GitBranch,
                    source: SuggestionSource::Git,
                    ..Default::default()
                },
                Suggestion {
                    text: "alpha".to_string(),
                    kind: SuggestionKind::GitBranch,
                    source: SuggestionSource::Git,
                    ..Default::default()
                },
            ],
        })
        .unwrap();
        drop(tx);
        handler.dynamic_rx = Some(rx);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let merged = handler.try_merge_dynamic(&parser, &mut buf);

        assert!(merged, "merge should have happened");
        let ordered: Vec<(SuggestionKind, String)> = handler
            .suggestions
            .iter()
            .map(|s| (s.kind, s.text.clone()))
            .collect();
        assert_eq!(
            ordered,
            vec![
                (SuggestionKind::GitBranch, "alpha".to_string()),
                (SuggestionKind::GitBranch, "zeta".to_string()),
                (SuggestionKind::FilePath, "Makefile".to_string()),
            ],
            "same-priority branches must tiebreak alphabetically and both land above files: {:?}",
            handler.suggestions,
        );
    }

    #[test]
    fn test_try_merge_dynamic_keeps_open_receiver_for_later_batches() {
        let mut handler = make_visible_handler(Vec::new());
        let base_ctx = gc_buffer::parse_command_context("", 0);
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(&base_ctx, false));
        handler.spawned_generation = handler.buffer_generation;

        let (tx, rx) = mpsc::channel::<DynamicResult>(2);
        tx.try_send(DynamicResult::Loaded {
            provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Branches),
            suggestions: vec![Suggestion {
                text: "main".to_string(),
                kind: SuggestionKind::GitBranch,
                source: SuggestionSource::Git,
                ..Default::default()
            }],
        })
        .unwrap();
        handler.dynamic_rx = Some(rx);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        assert!(handler.try_merge_dynamic(&parser, &mut buf));
        assert!(
            handler.dynamic_rx.is_some(),
            "open receiver must stay installed for later dynamic batches"
        );
        assert!(
            handler.dynamic_ctx.is_some(),
            "fresh context must survive until the dynamic channel disconnects"
        );

        tx.try_send(DynamicResult::Loaded {
            provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Tags),
            suggestions: vec![Suggestion {
                text: "v1.0".to_string(),
                kind: SuggestionKind::GitTag,
                source: SuggestionSource::Git,
                ..Default::default()
            }],
        })
        .unwrap();
        drop(tx);

        let mut buf = Vec::new();
        assert!(handler.try_merge_dynamic(&parser, &mut buf));
        let texts: Vec<&str> = handler
            .suggestions
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(texts, vec!["main", "v1.0"]);
        assert!(
            handler.dynamic_rx.is_none(),
            "receiver should clear after the final disconnected batch"
        );
        assert!(
            handler.dynamic_ctx.is_none(),
            "context should clear after the final disconnected batch"
        );
    }

    #[test]
    fn test_try_merge_dynamic_disconnected_rerenders_to_clear_loading() {
        // Regression: when the dynamic channel disconnects (generator task
        // finished without sending, or was aborted), `try_merge_dynamic`
        // previously cleared `dynamic_rx` but did NOT re-render. The popup
        // kept showing the loading indicator from its last paint because
        // render() reads `loading = self.dynamic_rx.is_some()` — without a
        // fresh render, the on-screen indicator is a stale snapshot. On an
        // idle shell this would stay stuck until the user typed or
        // dismissed manually.
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "static".to_string(),
            ..Default::default()
        }]);

        // Closed receiver: drop tx immediately so try_recv returns
        // Disconnected on the first call.
        let (tx, rx) = mpsc::channel::<DynamicResult>(1);
        drop(tx);
        handler.dynamic_rx = Some(rx);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        handler.try_merge_dynamic(&parser, &mut buf);

        assert!(
            handler.dynamic_rx.is_none(),
            "dynamic_rx must be cleared on Disconnected"
        );
        assert!(
            !buf.is_empty(),
            "Disconnected path must re-render so the loading indicator clears"
        );
    }

    #[test]
    fn test_render_survives_poisoned_parser_mutex() {
        // Regression: previously render() called `parser.lock().unwrap()`,
        // which panics on poison. A poisoned parser mutex (from any prior
        // panic inside a parser lock in Task B or elsewhere) must not take
        // down Task B's render path.
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "poisoned".to_string(),
            ..Default::default()
        }]);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));

        // Poison the mutex by panicking inside a guard.
        let parser_clone = parser.clone();
        let _ = std::thread::spawn(move || {
            let _guard = parser_clone.lock().unwrap();
            panic!("intentional poison for test");
        })
        .join();
        assert!(parser.is_poisoned(), "setup: mutex must be poisoned");

        // Must not panic.
        let mut buf = Vec::new();
        handler.render(&parser, &mut buf);
    }

    #[test]
    fn test_accept_suggestion_survives_poisoned_parser_mutex() {
        // Regression: previously accept_suggestion() called
        // `parser.lock().unwrap()`, which panics on poison. Must return
        // an empty byte vec instead so the PTY proxy can continue cleanly.
        let handler = make_selected_handler(Suggestion {
            text: "poisoned".to_string(),
            kind: SuggestionKind::Subcommand,
            source: SuggestionSource::Spec,
            ..Default::default()
        });
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));

        let parser_clone = parser.clone();
        let _ = std::thread::spawn(move || {
            let _guard = parser_clone.lock().unwrap();
            panic!("intentional poison for test");
        })
        .join();
        assert!(parser.is_poisoned(), "setup: mutex must be poisoned");

        let bytes = handler.accept_suggestion(&parser);
        assert!(
            bytes.is_empty(),
            "accept_suggestion with poisoned mutex must return empty, got {bytes:?}"
        );
    }

    #[test]
    fn test_trigger_survives_poisoned_parser_mutex() {
        // Regression: previously trigger() called `parser.lock().unwrap()`,
        // which panics on poison. trigger() is the main entry point of the
        // suggestion pipeline — it runs from the debounce loop, Task B's
        // buffer_dirty/cwd_dirty branches, and the SIGWINCH handler — so a
        // poisoned parser (from any prior panic inside a parser lock) must
        // not propagate up through trigger().
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "poisoned".to_string(),
            ..Default::default()
        }]);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));

        // Poison the mutex by panicking inside a guard.
        let parser_clone = parser.clone();
        let _ = std::thread::spawn(move || {
            let _guard = parser_clone.lock().unwrap();
            panic!("intentional poison for test");
        })
        .join();
        assert!(parser.is_poisoned(), "setup: mutex must be poisoned");

        // Must not panic — trigger should log a warning and return without
        // touching the parser on the poisoned path.
        let mut buf = Vec::new();
        handler.trigger(&parser, &mut buf);
    }

    #[test]
    fn test_accept_with_chaining_survives_poisoned_parser_mutex() {
        // Regression: previously accept_with_chaining() called
        // `parser.lock().unwrap()` on the directory-chaining path, which
        // panics on poison. accept_with_chaining() runs every time the
        // user Tab-accepts a directory suggestion, so a poisoned parser
        // must not take down the proxy.
        let mut handler = make_selected_handler(Suggestion {
            // Trailing '/' makes is_dir=true, which is what hits the
            // parser.lock().unwrap() path inside accept_with_chaining.
            text: "Desktop/".to_string(),
            kind: SuggestionKind::Directory,
            source: SuggestionSource::Filesystem,
            ..Default::default()
        });
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));

        // Poison the mutex by panicking inside a guard.
        let parser_clone = parser.clone();
        let _ = std::thread::spawn(move || {
            let _guard = parser_clone.lock().unwrap();
            panic!("intentional poison for test");
        })
        .join();
        assert!(parser.is_poisoned(), "setup: mutex must be poisoned");

        // Must not panic — accept_with_chaining should log a warning and
        // return an empty byte vec so Task A forwards nothing to the PTY.
        let mut buf = Vec::new();
        let bytes = handler.accept_with_chaining(&parser, &mut buf);
        assert!(
            bytes.is_empty(),
            "accept_with_chaining with poisoned mutex must return empty, got {bytes:?}"
        );
    }

    #[test]
    fn test_dismiss_clears_state() {
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "test".to_string(),
            ..Default::default()
        }]);

        let mut stdout_buf = Vec::new();
        handler.dismiss(&mut stdout_buf);

        assert!(!handler.visible);
        assert!(handler.suggestions.is_empty());
        assert!(handler.last_layout.is_some());
        let cleanup_ticket = handler.overlay_write_ticket();
        assert!(cleanup_ticket.cleanup_token.is_some());
        handler.commit_overlay_write(cleanup_ticket);
        assert!(handler.last_layout.is_none());
        assert!(!stdout_buf.is_empty());
    }

    #[test]
    fn test_dismiss_clears_committed_detail_layout() {
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "test".to_string(),
            ..Default::default()
        }]);
        handler.last_detail_layout = Some(DetailLayout {
            start_row: 5,
            start_col: 24,
            width: 30,
            height: 3,
            position: gc_overlay::DetailPosition::SideRight,
        });

        let mut stdout_buf = Vec::new();
        handler.dismiss(&mut stdout_buf);

        let output = String::from_utf8_lossy(&stdout_buf);
        assert!(
            output.contains("\x1b[6;25H"),
            "dismiss must clear the committed detail rectangle: {output:?}"
        );
        let cleanup_ticket = handler.overlay_write_ticket();
        assert!(
            cleanup_ticket.cleanup_token.is_some(),
            "dismiss cleanup must remain pending until stdout write ack"
        );
        assert!(handler.last_layout.is_some());
        assert!(handler.last_detail_layout.is_some());

        handler.commit_overlay_write(cleanup_ticket);

        assert!(handler.last_layout.is_none());
        assert!(handler.last_detail_layout.is_none());
    }

    #[test]
    fn test_trigger_idempotent_when_buffer_unchanged() {
        // Scenario:
        //   1. A prior `trigger()` populated the popup with static
        //      suggestions — visible=true, last_trigger_fingerprint is
        //      set for buffer B (fingerprint stamped on successful render
        //      in the `!result.suggestions.is_empty()` arm).
        //   2. A spurious re-trigger fires with buffer still at B (e.g.
        //      debounce loop tick, or SIGWINCH / Task B re-trigger without
        //      any intervening buffer edit).
        //   3. Without the idempotency guard, `suggest_sync` re-runs. If
        //      it returns empty with no async generators, the
        //      empty-no-generators arm calls `self.dismiss(stdout)`,
        //      emitting a clear-popup ANSI sequence and tearing down the
        //      popup — it disappears for no user-driven reason.
        //
        // `trigger()` fingerprints (buffer_hash, cursor_offset, env_hash)
        // and short-circuits when the fingerprint matches AND the popup is
        // still visible. ESC clears the fingerprint (via `dismiss()`), and a
        // genuine buffer or environment edit produces a different fingerprint.
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "prior-static".to_string(),
            ..Default::default()
        }]);

        // Drive the parser to report a non-empty buffer. OSC 7770 ;
        // <cursor> ; <buffer> BEL is the shell-integration buffer report
        // consumed by `gc-parser` (see performer.rs OSC 7770 handler).
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let buffer = "xyzbogus";
        let cursor = buffer.chars().count();
        let osc = format!("\x1b]7770;{cursor};{buffer}\x07");
        parser.lock().unwrap().process_bytes(osc.as_bytes());
        assert_eq!(
            parser.lock().unwrap().state().command_buffer(),
            Some(buffer),
            "setup: OSC 7770 must land in command_buffer"
        );

        // Seed the fingerprint as if a prior trigger had populated this
        // popup for this exact buffer+cursor with no shell env snapshot.
        // This matches what the real code path sets on the
        // `!result.suggestions.is_empty()` arm.
        handler.last_trigger_fingerprint = Some(buffer_fingerprint(buffer, cursor, None));

        // First re-trigger: must be a full no-op (guard short-circuits
        // BEFORE suggest_sync runs, so no dismiss, no render, no writes).
        let mut buf1 = Vec::new();
        handler.trigger(&parser, &mut buf1);
        assert!(
            handler.visible,
            "popup must remain visible after idempotent re-trigger"
        );
        assert_eq!(
            handler.suggestions.len(),
            1,
            "prior static suggestion must survive idempotent re-trigger"
        );
        assert!(
            buf1.is_empty(),
            "idempotent re-trigger must not emit ANY bytes to stdout \
             (no clear-popup sequence, no re-render), got {:?}",
            String::from_utf8_lossy(&buf1)
        );

        // Second re-trigger with unchanged state: still a full no-op.
        let mut buf2 = Vec::new();
        handler.trigger(&parser, &mut buf2);
        assert!(
            handler.visible,
            "popup must remain visible after second idempotent re-trigger"
        );
        assert!(
            buf2.is_empty(),
            "second idempotent re-trigger must not emit ANY bytes, got {:?}",
            String::from_utf8_lossy(&buf2)
        );
    }

    #[test]
    fn trigger_recomputes_when_shell_env_changes_for_same_buffer() {
        use gc_suggest::providers::command_completion::Sources;

        let mut handler = make_handler();
        handler.engine = Arc::new(
            SuggestionEngine::new(&[PathBuf::from(".")])
                .unwrap()
                .with_suggest_config(50, false, 0, false, false, false, true)
                // Needs a runtime.
                .with_fallback(Sources {
                    cobra: false,
                    clap: Vec::new(),
                    zsh: false,
                }),
        );
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        {
            let mut p = parser.lock().unwrap();
            p.state_mut().accept_reports("s3cret".into());
            p.process_bytes(b"\x1b]7773;s3cret;AWS_REGION%3Dus-east-1\x07");
            p.state_mut()
                .predict_command_buffer("echo $AWS".to_string(), 9);
        }

        let mut first = Vec::new();
        handler.trigger(&parser, &mut first);
        handler.commit_overlay_write(handler.overlay_write_ticket());
        assert!(
            handler.suggestions.iter().any(|s| s.text == "$AWS_REGION"),
            "setup: first trigger should use initial shell env, got {:?}",
            handler
                .suggestions
                .iter()
                .map(|s| &s.text)
                .collect::<Vec<_>>()
        );

        {
            let mut p = parser.lock().unwrap();
            p.process_bytes(b"\x1b]7773;s3cret;AWS_PROFILE%3Dloftyworks-pay-dev\x07");
        }

        let mut second = Vec::new();
        handler.trigger(&parser, &mut second);

        assert!(
            handler.suggestions.iter().any(|s| s.text == "$AWS_PROFILE"),
            "same-buffer re-trigger must observe updated shell env, got {:?}",
            handler
                .suggestions
                .iter()
                .map(|s| &s.text)
                .collect::<Vec<_>>()
        );
        assert!(
            handler.suggestions.iter().all(|s| s.text != "$AWS_REGION"),
            "updated shell env should replace prior snapshot, got {:?}",
            handler
                .suggestions
                .iter()
                .map(|s| &s.text)
                .collect::<Vec<_>>()
        );
    }

    fn make_handler() -> InputHandler {
        InputHandler {
            engine: Arc::new(SuggestionEngine::new(&[PathBuf::from(".")]).unwrap()),
            overlay: OverlayState::new(),
            suggestions: Vec::new(),
            last_layout: None,
            visible: false,
            trigger_requested: false,
            max_visible: DEFAULT_MAX_VISIBLE,
            trigger_chars: DEFAULT_TRIGGER_CHARS.to_vec(),
            debounce_suppressed: false,
            auto_trigger: true,
            keybindings: Keybindings::default(),
            theme: PopupTheme::default(),
            auto_themes: None,
            background: Background::default(),
            generator_timeout_ms: DEFAULT_GENERATOR_TIMEOUT_MS,
            dynamic_rx: None,
            dynamic_task: None,
            dynamic_notify: Arc::new(Notify::new()),
            feedback_tick_notify: Arc::new(Notify::new()),
            feedback: AsyncFeedback::Idle,
            feedback_dismiss_ms: 1200,
            pending_failed: Vec::new(),
            pending_empty_count: 0,
            dynamic_ctx: None,
            dynamic_cwd: None,
            terminal_profile: TerminalProfile::for_ghostty(),
            overlay_scroll_deficit: 0,
            last_trigger_fingerprint: None,
            buffer_generation: 0,
            spawned_generation: 0,
            render_block_ms: 0,
            min_popup_width: DEFAULT_MIN_POPUP_WIDTH,
            max_popup_width: DEFAULT_MAX_POPUP_WIDTH,
            detail_box_mode: DescriptionBoxMode::Off,
            detail_box_max_width: 60,
            detail_box_lines: 5,
            detail_box_debounce_ms: 80,
            last_detail_layout: None,
            detail_redraw_notify: Arc::new(Notify::new()),
            detail_debounce: DetailDebounceState::default(),
            output_epoch: 0,
            overlay_render_generation: 0,
            pending_overlay_render: None,
            overlay_cleanup_generation: 0,
            pending_overlay_cleanup: None,
            tab_accepts_top: false,
            crashed_providers: Arc::default(),
            retired: false,
            wrap_navigation: false,
            previews: Previews::default(),
            commands: CommandRecorder::default(),
            suggest_cwd: PathBuf::from("."),
            word_accept_target: None,
            ghost: GhostText::default(),
        }
    }

    /// Test builder: set up a visible popup with suggestions and a default layout.
    fn make_visible_handler(suggestions: Vec<Suggestion>) -> InputHandler {
        let mut h = make_handler();
        h.suggestions = suggestions;
        h.visible = true;
        h.last_layout = Some(PopupLayout {
            start_row: 5,
            start_col: 0,
            width: 20,
            height: 1,
            scroll_deficit: 0,
        });
        h
    }

    fn numbered_suggestions(count: usize) -> Vec<Suggestion> {
        (0..count)
            .map(|n| Suggestion {
                text: format!("item-{n}"),
                kind: SuggestionKind::Command,
                source: SuggestionSource::Spec,
                ..Default::default()
            })
            .collect()
    }

    fn command_suggestion(text: &str, description: Option<&str>) -> Suggestion {
        Suggestion {
            text: text.to_string(),
            description: description.map(str::to_string),
            kind: SuggestionKind::Command,
            source: SuggestionSource::Spec,
            ..Default::default()
        }
    }

    /// Test builder: visible handler with a single selected suggestion.
    fn make_selected_handler(suggestion: Suggestion) -> InputHandler {
        let mut h = make_visible_handler(vec![suggestion]);
        h.overlay.selected = Some(0);
        h
    }

    #[test]
    fn rerank_live_honors_substring_match_mode() {
        // The live keystroke filter (issue #149) runs through rerank_live,
        // shared by both async merge paths. In Substring mode a candidate that
        // only matches as a subsequence ("calendar" for "cl") must be dropped;
        // the contiguous match ("clone") survives. This guards against either
        // merge site silently reverting to fuzzy-only ranking.
        use gc_config::MatchMode;

        let substring = make_handler().with_match_mode(MatchMode::Substring);
        let ranked = substring.rerank_live(
            &parse_command_context("cl", 2),
            Path::new("/"),
            vec![
                command_suggestion("clone", None),
                command_suggestion("calendar", None),
            ],
        );
        let texts: Vec<&str> = ranked.iter().map(|s| s.text.as_str()).collect();
        assert!(
            texts.contains(&"clone"),
            "contiguous 'cl' must survive substring mode: {texts:?}"
        );
        assert!(
            !texts.contains(&"calendar"),
            "subsequence-only 'c..l' must be dropped in substring mode: {texts:?}"
        );

        // Contrast: the default fuzzy handler keeps the subsequence match.
        let fuzzy = make_handler();
        let ranked = fuzzy.rerank_live(
            &parse_command_context("cl", 2),
            Path::new("/"),
            vec![
                command_suggestion("clone", None),
                command_suggestion("calendar", None),
            ],
        );
        let texts: Vec<&str> = ranked.iter().map(|s| s.text.as_str()).collect();
        assert!(
            texts.contains(&"calendar"),
            "default fuzzy mode keeps the c..l subsequence: {texts:?}"
        );
    }

    #[test]
    fn rerank_live_empty_word_keeps_full_pool_ordered() {
        // Empty word must neither filter nor truncate — the full pool is
        // preserved, ordered by priority then text. Guards the empty-query
        // branch both merge paths share.
        let handler = make_handler();
        let ranked = handler.rerank_live(
            &parse_command_context("", 0),
            Path::new("/"),
            vec![
                command_suggestion("zebra", None),
                command_suggestion("alpha", None),
            ],
        );
        assert_eq!(ranked.len(), 2, "empty word keeps every candidate");
        assert_eq!(
            ranked[0].text, "alpha",
            "equal-priority candidates fall back to alphabetical order"
        );
    }

    #[test]
    fn test_page_down_when_visible_advances_selection() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        handler.overlay.selected = Some(5);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::PageDown, &parser, &mut buf);

        assert!(result.is_empty());
        assert_eq!(handler.overlay.selected, Some(15));
    }

    #[test]
    fn test_page_down_uses_effective_popup_height_on_short_terminal() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        handler.overlay.selected = Some(5);
        handler.overlay.scroll_offset = 0;
        handler.last_layout = Some(PopupLayout {
            start_row: 1,
            start_col: 0,
            width: 20,
            height: 3,
            scroll_deficit: 0,
        });
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(4, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::PageDown, &parser, &mut buf);

        assert!(result.is_empty());
        assert_eq!(handler.overlay.selected, Some(8));
        assert_eq!(handler.overlay.scroll_offset, 6);
        let selected = handler.overlay.selected.unwrap();
        assert!(handler.overlay.scroll_offset <= selected);
        assert!(selected < handler.overlay.scroll_offset + 3);
    }

    #[test]
    fn test_page_up_uses_effective_popup_height_on_short_terminal() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        handler.overlay.selected = Some(8);
        handler.overlay.scroll_offset = 6;
        handler.last_layout = Some(PopupLayout {
            start_row: 1,
            start_col: 0,
            width: 20,
            height: 3,
            scroll_deficit: 0,
        });
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(4, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::PageUp, &parser, &mut buf);

        assert!(result.is_empty());
        assert_eq!(handler.overlay.selected, Some(5));
        assert_eq!(handler.overlay.scroll_offset, 5);
        let selected = handler.overlay.selected.unwrap();
        assert!(handler.overlay.scroll_offset <= selected);
        assert!(selected < handler.overlay.scroll_offset + 3);
    }

    #[test]
    fn test_end_uses_effective_popup_height_with_bordered_short_terminal() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        handler.theme = PopupTheme {
            borders: true,
            ..PopupTheme::default()
        };
        handler.last_layout = Some(PopupLayout {
            start_row: 1,
            start_col: 0,
            width: 20,
            height: 5,
            scroll_deficit: 0,
        });
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(6, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::End, &parser, &mut buf);

        assert!(result.is_empty());
        assert_eq!(handler.overlay.selected, Some(49));
        assert_eq!(handler.overlay.scroll_offset, 47);
        let selected = handler.overlay.selected.unwrap();
        assert!(handler.overlay.scroll_offset <= selected);
        assert!(selected < handler.overlay.scroll_offset + 3);
    }

    #[test]
    fn test_page_down_uses_configured_height_when_borderless_popup_suppressed() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        handler.overlay.selected = Some(5);
        handler.overlay.scroll_offset = 0;
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(1, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::PageDown, &parser, &mut buf);

        assert!(result.is_empty());
        assert!(handler.visible);
        assert_eq!(handler.overlay.selected, Some(15));
        assert_eq!(handler.overlay.scroll_offset, 6);
    }

    #[test]
    fn test_end_uses_configured_height_when_bordered_popup_suppressed() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        handler.theme = PopupTheme {
            borders: true,
            ..PopupTheme::default()
        };
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(3, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::End, &parser, &mut buf);

        assert!(result.is_empty());
        assert!(handler.visible);
        assert_eq!(handler.overlay.selected, Some(49));
        assert_eq!(handler.overlay.scroll_offset, 40);
    }

    #[test]
    fn test_page_up_when_visible_retreats_selection() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        handler.overlay.selected = Some(15);
        handler.overlay.scroll_offset = 6;
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::PageUp, &parser, &mut buf);

        assert!(result.is_empty());
        assert_eq!(handler.overlay.selected, Some(5));
    }

    #[test]
    fn test_home_when_visible_jumps_to_zero() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        handler.overlay.selected = Some(20);
        handler.overlay.scroll_offset = 11;
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::Home, &parser, &mut buf);

        assert!(result.is_empty());
        assert_eq!(handler.overlay.selected, Some(0));
        assert_eq!(handler.overlay.scroll_offset, 0);
    }

    #[test]
    fn test_end_when_visible_jumps_to_last() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::End, &parser, &mut buf);

        assert!(result.is_empty());
        assert_eq!(handler.overlay.selected, Some(49));
        assert_eq!(handler.overlay.scroll_offset, 40);
    }

    #[test]
    fn test_page_down_intercepted_when_visible_returns_empty_bytes() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::PageDown, &parser, &mut buf);

        assert!(result.is_empty());
    }

    #[test]
    fn test_split_page_up_sequence_is_buffered_until_visible_popup_can_intercept() {
        let mut key_parser = crate::input::KeyParser::new();
        let mut handler = make_visible_handler(numbered_suggestions(50));
        handler.overlay.selected = Some(15);
        handler.overlay.scroll_offset = 6;
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let first_keys = key_parser.parse(b"\x1B[5");
        assert!(first_keys.is_empty());
        assert!(handler.visible);

        let second_keys = key_parser.parse(b"~");
        assert_eq!(second_keys, vec![KeyEvent::PageUp]);
        let result = handler.process_key(&second_keys[0], &parser, &mut buf);

        assert!(result.is_empty());
        assert!(handler.visible);
        assert_eq!(handler.overlay.selected, Some(5));
    }

    #[test]
    fn test_page_down_when_hidden_forwards_bytes() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::PageDown, &parser, &mut buf);

        assert_eq!(result, b"\x1B[6~");
    }

    #[test]
    fn test_page_up_when_hidden_forwards_bytes() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::PageUp, &parser, &mut buf);

        assert_eq!(result, b"\x1B[5~");
    }

    #[test]
    fn test_home_when_hidden_forwards_bytes() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::Home, &parser, &mut buf);

        assert_eq!(result, b"\x1B[H");
    }

    #[test]
    fn test_end_when_hidden_forwards_bytes() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::End, &parser, &mut buf);

        assert_eq!(result, b"\x1B[F");
    }

    #[test]
    fn test_hidden_home_end_alternate_encodings_forward_verbatim() {
        for raw in [
            b"\x1B[1~".as_slice(),
            b"\x1B[4~",
            b"\x1B[7~",
            b"\x1B[8~",
            b"\x1BOH",
            b"\x1BOF",
        ] {
            let events = crate::input::parse_keys(raw);
            assert_eq!(events.len(), 1, "expected one parsed event for {raw:?}");

            let mut handler = make_handler();
            let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
            let mut buf = Vec::new();

            let result = handler.process_key(&events[0], &parser, &mut buf);

            assert_eq!(result, raw, "hidden popup must forward {raw:?} unchanged");
        }
    }

    /// Regression: the hidden-popup path must forward arrows byte-for-byte.
    /// The rewrite this guards against (SS3 decoded, CSI re-emitted) happened
    /// inside `process_key`, so asserting only on `parse_keys`/`key_to_bytes`
    /// would not catch it coming back. Mirrors
    /// `test_hidden_home_end_alternate_encodings_forward_verbatim`.
    #[test]
    fn test_hidden_arrow_encodings_forward_verbatim() {
        for raw in [
            b"\x1B[A".as_slice(),
            b"\x1B[B",
            b"\x1B[C",
            b"\x1B[D",
            b"\x1BOA",
            b"\x1BOB",
            b"\x1BOC",
            b"\x1BOD",
        ] {
            let events = crate::input::parse_keys(raw);
            assert_eq!(events.len(), 1, "expected one parsed event for {raw:?}");

            let mut handler = make_handler();
            let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
            let mut buf = Vec::new();

            let result = handler.process_key(&events[0], &parser, &mut buf);

            assert_eq!(result, raw, "hidden popup must forward {raw:?} unchanged");
        }
    }

    /// The visible popup swallows up/down (navigation) and dismisses on
    /// left/right — in either encoding — and what it does forward keeps the
    /// encoding it arrived in.
    #[test]
    fn test_visible_popup_arrow_encodings() {
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        for raw in [b"\x1BOA".as_slice(), b"\x1BOB"] {
            let events = crate::input::parse_keys(raw);
            let mut handler = make_visible_handler(numbered_suggestions(50));
            let result = handler.process_key(&events[0], &parser, &mut buf);
            assert!(result.is_empty(), "{raw:?} must be consumed by the popup");
            assert!(handler.visible, "{raw:?} must not dismiss the popup");
        }

        for raw in [b"\x1BOC".as_slice(), b"\x1BOD"] {
            let events = crate::input::parse_keys(raw);
            let mut handler = make_visible_handler(numbered_suggestions(50));
            let result = handler.process_key(&events[0], &parser, &mut buf);
            assert_eq!(result, raw, "{raw:?} must be forwarded unchanged");
            assert!(!handler.visible, "{raw:?} must dismiss the popup");
        }
    }

    #[test]
    fn test_visible_home_end_csi_7_8_tilde_navigate() {
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let mut home_handler = make_visible_handler(numbered_suggestions(50));
        home_handler.overlay.selected = Some(20);
        home_handler.overlay.scroll_offset = 11;
        let home_result = home_handler.process_key(&KeyEvent::HomeCsi7Tilde, &parser, &mut buf);

        assert!(home_result.is_empty());
        assert!(home_handler.visible);
        assert_eq!(home_handler.overlay.selected, Some(0));
        assert_eq!(home_handler.overlay.scroll_offset, 0);

        let mut end_handler = make_visible_handler(numbered_suggestions(50));
        let end_result = end_handler.process_key(&KeyEvent::EndCsi8Tilde, &parser, &mut buf);

        assert!(end_result.is_empty());
        assert!(end_handler.visible);
        assert_eq!(end_handler.overlay.selected, Some(49));
        assert_eq!(end_handler.overlay.scroll_offset, 40);
    }

    #[test]
    fn test_visible_home_variants_jump_to_zero() {
        for key in [
            KeyEvent::Home,
            KeyEvent::HomeCsiTilde,
            KeyEvent::HomeCsi7Tilde,
            KeyEvent::HomeSs3,
        ] {
            let mut handler = make_visible_handler(numbered_suggestions(50));
            handler.overlay.selected = Some(20);
            handler.overlay.scroll_offset = 11;
            let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
            let mut buf = Vec::new();

            let result = handler.process_key(&key, &parser, &mut buf);

            assert!(result.is_empty(), "{key:?} should be intercepted");
            assert!(handler.visible, "{key:?} should not dismiss popup");
            assert_eq!(handler.overlay.selected, Some(0), "{key:?}");
            assert_eq!(handler.overlay.scroll_offset, 0, "{key:?}");
        }
    }

    #[test]
    fn test_visible_end_variants_jump_to_last() {
        for key in [
            KeyEvent::End,
            KeyEvent::EndCsiTilde,
            KeyEvent::EndCsi8Tilde,
            KeyEvent::EndSs3,
        ] {
            let mut handler = make_visible_handler(numbered_suggestions(50));
            let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
            let mut buf = Vec::new();

            let result = handler.process_key(&key, &parser, &mut buf);

            assert!(result.is_empty(), "{key:?} should be intercepted");
            assert!(handler.visible, "{key:?} should not dismiss popup");
            assert_eq!(handler.overlay.selected, Some(49), "{key:?}");
            assert_eq!(handler.overlay.scroll_offset, 40, "{key:?}");
        }
    }

    #[test]
    fn test_page_navigation_does_not_dismiss_popup() {
        for key in [
            KeyEvent::PageUp,
            KeyEvent::PageDown,
            KeyEvent::Home,
            KeyEvent::HomeCsiTilde,
            KeyEvent::HomeCsi7Tilde,
            KeyEvent::HomeSs3,
            KeyEvent::End,
            KeyEvent::EndCsiTilde,
            KeyEvent::EndCsi8Tilde,
            KeyEvent::EndSs3,
        ] {
            let mut handler = make_visible_handler(numbered_suggestions(50));
            handler.overlay.selected = Some(5);
            let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
            let mut buf = Vec::new();

            handler.process_key(&key, &parser, &mut buf);

            assert!(handler.visible, "{key:?} should not dismiss popup");
        }
    }

    #[test]
    fn test_page_down_then_accept_uses_new_selection() {
        let mut handler = make_visible_handler(numbered_suggestions(50));
        handler.overlay.selected = Some(5);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let page_result = handler.process_key(&KeyEvent::PageDown, &parser, &mut buf);
        assert!(page_result.is_empty());

        let accept_result = handler.process_key(&KeyEvent::Tab, &parser, &mut buf);
        let accepted = String::from_utf8_lossy(&accept_result);

        assert!(
            accepted.contains("item-15"),
            "expected accept to use paged selection, got {accepted:?}"
        );
    }

    #[test]
    fn test_trigger_requested_on_space() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.process_key(&KeyEvent::Printable(' '), &parser, &mut buf);
        assert!(handler.has_pending_trigger());
    }

    #[test]
    fn test_visible_printable_clears_popup_before_forwarding() {
        let mut handler = make_visible_handler(numbered_suggestions(3));
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::Printable('a'), &parser, &mut buf);

        assert_eq!(result, b"a");
        assert!(!handler.visible);
        assert!(handler.last_layout.is_some());
        assert!(handler.has_pending_trigger());
        let output = String::from_utf8_lossy(&buf);
        assert!(
            output.contains("\x1b[6;1H"),
            "clear must be emitted before forwarding printable key: {output:?}"
        );
        let cleanup_ticket = handler.overlay_write_ticket();
        assert!(cleanup_ticket.cleanup_token.is_some());
        handler.commit_overlay_write(cleanup_ticket);
        assert!(handler.last_layout.is_none());
    }

    #[test]
    fn test_visible_backspace_clears_popup_before_forwarding() {
        let mut handler = make_visible_handler(numbered_suggestions(3));
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        let result = handler.process_key(&KeyEvent::Backspace, &parser, &mut buf);

        assert_eq!(result, vec![0x7f]);
        assert!(!handler.visible);
        assert!(handler.last_layout.is_some());
        assert!(handler.has_pending_trigger());
        assert!(
            !buf.is_empty(),
            "backspace should clear the visible popup first"
        );
        let cleanup_ticket = handler.overlay_write_ticket();
        assert!(cleanup_ticket.cleanup_token.is_some());
        handler.commit_overlay_write(cleanup_ticket);
        assert!(handler.last_layout.is_none());
    }

    #[test]
    fn test_trigger_not_requested_on_alpha() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.process_key(&KeyEvent::Printable('a'), &parser, &mut buf);
        assert!(!handler.has_pending_trigger());
    }

    #[test]
    fn test_ctrl_space_triggers_immediately() {
        let kb = Keybindings {
            trigger: KeyEvent::CtrlSpace.into(),
            ..Keybindings::default()
        };
        let mut handler = make_handler().with_keybindings(kb);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.process_key(&KeyEvent::CtrlSpace, &parser, &mut buf);
        // CtrlSpace triggers immediately — does NOT set trigger_requested
        assert!(!handler.has_pending_trigger());
    }

    #[test]
    fn test_ctrl_slash_triggers_immediately() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.process_key(&KeyEvent::CtrlSlash, &parser, &mut buf);
        // CtrlSlash is the default trigger — fires immediately
        assert!(!handler.has_pending_trigger());
    }

    #[test]
    fn test_handler_starts_not_visible() {
        let handler = make_handler();
        // Accessing the private field directly — the public `is_visible()`
        // accessor was removed as dead API.
        assert!(!handler.visible);
        assert!(!handler.has_pending_trigger());
    }

    #[test]
    fn test_tab_accept_directory_predicts_buffer() {
        let mut handler = make_selected_handler(Suggestion {
            text: "Desktop/".to_string(),
            kind: SuggestionKind::Directory,
            source: SuggestionSource::Filesystem,
            ..Default::default()
        });

        // Simulate buffer "cd " with cursor at 3
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        {
            let mut p = parser.lock().unwrap();
            p.state_mut().predict_command_buffer("cd ".to_string(), 3);
        }

        let mut buf = Vec::new();
        handler.process_key(&KeyEvent::Tab, &parser, &mut buf);

        // Should NOT use deferred trigger — triggers immediately
        assert!(
            !handler.has_pending_trigger(),
            "directory Tab should trigger immediately, not defer"
        );
        // Parser buffer should be updated to predicted state
        {
            let p = parser.lock().unwrap();
            assert_eq!(p.state().command_buffer(), Some("cd Desktop/"));
            assert_eq!(p.state().buffer_cursor(), 11);
        }
    }

    #[test]
    fn test_tab_accept_file_dismisses() {
        let mut handler = make_selected_handler(Suggestion {
            text: "README.md".to_string(),
            kind: SuggestionKind::FilePath,
            source: SuggestionSource::Filesystem,
            ..Default::default()
        });

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        let result = handler.process_key(&KeyEvent::Tab, &parser, &mut buf);
        assert!(
            !handler.visible,
            "popup should dismiss after accepting a file"
        );
        assert!(
            result.ends_with(b" "),
            "accepting a file should append trailing space, got: {result:?}"
        );
    }

    #[test]
    fn test_tab_accept_flag_ending_with_equals_no_space() {
        let mut handler = make_selected_handler(Suggestion {
            text: "--output=".to_string(),
            kind: SuggestionKind::Flag,
            source: SuggestionSource::Spec,
            ..Default::default()
        });

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        let result = handler.process_key(&KeyEvent::Tab, &parser, &mut buf);
        assert!(
            !result.ends_with(b" "),
            "flags ending with = should NOT get trailing space, got: {result:?}"
        );
    }

    #[test]
    fn test_custom_trigger_chars() {
        let mut handler = make_handler().with_trigger_chars(&['@', '#']);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        // '@' should trigger with custom config
        handler.process_key(&KeyEvent::Printable('@'), &parser, &mut buf);
        assert!(handler.has_pending_trigger());
        handler.clear_trigger_request();

        // Space should NOT trigger with custom config (not in set)
        handler.process_key(&KeyEvent::Printable(' '), &parser, &mut buf);
        assert!(!handler.has_pending_trigger());
    }

    #[test]
    fn test_enter_no_selection_forwards_enter() {
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "test".to_string(),
            ..Default::default()
        }]);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        let result = handler.process_key(&KeyEvent::Enter, &parser, &mut buf);

        assert_eq!(
            result,
            vec![0x0D],
            "should forward Enter when nothing selected"
        );
        assert!(!handler.visible, "popup should be dismissed");
    }

    #[test]
    fn test_tab_no_selection_forwards_tab() {
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "test".to_string(),
            ..Default::default()
        }]);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        let result = handler.process_key(&KeyEvent::Tab, &parser, &mut buf);

        assert_eq!(
            result,
            vec![0x09],
            "should forward Tab when nothing selected"
        );
        assert!(!handler.visible, "popup should be dismissed");
    }

    // --- tab_accepts_top (issue #150) ---

    #[test]
    fn test_tab_accepts_top_accepts_first_when_enabled() {
        let mut handler = make_visible_handler(vec![
            command_suggestion("status", None),
            command_suggestion("stash", None),
        ])
        .with_tab_accepts_top(true);
        assert_eq!(
            handler.overlay.selected, None,
            "precondition: no manual navigation"
        );

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        let result = handler.process_key(&KeyEvent::Tab, &parser, &mut buf);

        assert_ne!(
            result,
            vec![0x09],
            "Tab should accept the top item, not forward a literal tab"
        );
        assert!(
            result.ends_with(b"status "),
            "accepting the top command inserts it with a trailing space, got {result:?}"
        );
        assert!(!handler.visible, "popup should dismiss after accepting");
    }

    #[test]
    fn test_tab_accepts_top_disabled_still_forwards_tab() {
        // Default (flag off) preserves the historical "navigate first" flow.
        let mut handler = make_visible_handler(vec![command_suggestion("status", None)]);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        let result = handler.process_key(&KeyEvent::Tab, &parser, &mut buf);

        assert_eq!(
            result,
            vec![0x09],
            "default behavior: forward literal tab when nothing navigated"
        );
        assert!(!handler.visible);
    }

    #[test]
    fn test_tab_accepts_top_does_not_hijack_enter() {
        // Enter must keep running the command line even with the flag on, so a
        // stray Enter never silently accepts a suggestion into a command the
        // user meant to run verbatim.
        let mut handler = make_visible_handler(vec![command_suggestion("status", None)])
            .with_tab_accepts_top(true);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        let result = handler.process_key(&KeyEvent::Enter, &parser, &mut buf);

        assert_eq!(
            result,
            vec![0x0D],
            "Enter forwards CR even with tab_accepts_top enabled"
        );
        assert!(!handler.visible);
    }

    #[test]
    fn test_tab_accepts_top_with_no_suggestions_forwards_tab() {
        // A feedback-only popup (Loading/Empty/Error, zero suggestions) has no
        // top item to accept, so Tab still forwards a literal tab.
        let mut handler = make_visible_handler(vec![]).with_tab_accepts_top(true);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        let result = handler.process_key(&KeyEvent::Tab, &parser, &mut buf);

        assert_eq!(result, vec![0x09]);
    }

    #[test]
    fn test_tab_accepts_top_respects_existing_navigation() {
        // A real selection wins over the preselect fallback: Tab accepts the
        // navigated item, not the top.
        let mut handler = make_visible_handler(vec![
            command_suggestion("status", None),
            command_suggestion("stash", None),
        ])
        .with_tab_accepts_top(true);
        handler.overlay.selected = Some(1); // navigated to "stash"

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        let result = handler.process_key(&KeyEvent::Tab, &parser, &mut buf);

        assert!(
            result.ends_with(b"stash "),
            "should accept the navigated item, got {result:?}"
        );
    }

    #[test]
    fn test_tab_accepts_top_accept_rebound_to_enter_accepts_top() {
        // The documented "contradictory double-opt-in": both `accept` and
        // `accept_and_enter` are bound to Enter (accept_and_enter's default),
        // while tab_accepts_top is on and the user has not navigated. Because
        // process_key_visible checks `accept` before `accept_and_enter`, Enter
        // hits the `accept` branch — whose effective_selected() resolves the
        // preselect fallback to Some(0) — and accepts the top item ("status ").
        // Reversing the two checks would instead hit `accept_and_enter`, which
        // reads the raw overlay.selected (None here) and returns a bare carriage
        // return (vec![0x0D]) that runs the line WITHOUT accepting. This test
        // therefore pins the dispatch ordering: a reorder flips the result from
        // "accept top" to "bare CR" and trips the assertions below.
        let mut handler = make_visible_handler(vec![
            command_suggestion("status", None),
            command_suggestion("stash", None),
        ])
        .with_tab_accepts_top(true);
        handler.keybindings.accept = KeyEvent::Enter.into();
        handler.keybindings.accept_and_enter = KeyEvent::Enter.into();
        assert_eq!(
            handler.overlay.selected, None,
            "precondition: no manual navigation"
        );

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        let result = handler.process_key(&KeyEvent::Enter, &parser, &mut buf);

        assert!(
            result.ends_with(b"status "),
            "Enter (accept checked before accept_and_enter) should accept the top item, got {result:?}"
        );
        assert_ne!(
            result,
            vec![0x0D],
            "must not forward a bare carriage return — that is the reversed-dispatch behavior"
        );
        assert!(!handler.visible, "popup should dismiss after accepting");
    }

    #[test]
    fn test_tab_accepts_top_chains_into_top_directory() {
        // Accepting a directory at the top via the preselect fallback must still
        // drive cd-chaining (predict the buffer + re-trigger) exactly as an
        // explicitly-selected directory does, even though overlay.selected was
        // never set.
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "Desktop/".to_string(),
            kind: SuggestionKind::Directory,
            source: SuggestionSource::Filesystem,
            ..Default::default()
        }])
        .with_tab_accepts_top(true);
        assert_eq!(
            handler.overlay.selected, None,
            "precondition: no navigation"
        );

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        {
            let mut p = parser.lock().unwrap();
            p.state_mut().predict_command_buffer("cd ".to_string(), 3);
        }

        let mut buf = Vec::new();
        handler.process_key(&KeyEvent::Tab, &parser, &mut buf);

        let p = parser.lock().unwrap();
        assert_eq!(
            p.state().command_buffer(),
            Some("cd Desktop/"),
            "preselected directory should chain like a navigated one"
        );
    }

    #[test]
    fn test_update_config_toggles_tab_accepts_top() {
        // The flag hot-reloads through update_config like the other popup fields.
        let mut handler = make_visible_handler(vec![command_suggestion("status", None)]);
        assert_eq!(
            handler.effective_selected(),
            None,
            "default: no preselect fallback"
        );

        handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/'],
            DEFAULT_MAX_VISIBLE,
            1200,
            true,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            true, // tab_accepts_top
        );

        assert_eq!(
            handler.effective_selected(),
            Some(0),
            "hot-reload should enable the top-item preselect fallback"
        );
    }

    #[test]
    fn test_update_config_disables_tab_accepts_top() {
        // The on->off direction is the riskier reload: a stale `true` left
        // behind would keep silently hijacking Tab. update_config must clear
        // the field, not just set it.
        let mut handler = make_visible_handler(vec![command_suggestion("status", None)])
            .with_tab_accepts_top(true);
        assert_eq!(
            handler.effective_selected(),
            Some(0),
            "precondition: flag on yields the top-item preselect fallback"
        );

        handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/'],
            DEFAULT_MAX_VISIBLE,
            1200,
            true,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false, // tab_accepts_top
        );

        assert_eq!(
            handler.effective_selected(),
            None,
            "hot-reload should clear the top-item preselect fallback"
        );
    }

    // --- parse_key_name tests ---

    #[test]
    fn test_parse_key_name_all_supported() {
        assert_eq!(parse_key_name("tab").unwrap(), KeyEvent::Tab);
        assert_eq!(parse_key_name("enter").unwrap(), KeyEvent::Enter);
        assert_eq!(parse_key_name("escape").unwrap(), KeyEvent::Escape);
        assert_eq!(parse_key_name("backspace").unwrap(), KeyEvent::Backspace);
        assert_eq!(parse_key_name("ctrl+space").unwrap(), KeyEvent::CtrlSpace);
        assert_eq!(parse_key_name("ctrl+/").unwrap(), KeyEvent::CtrlSlash);
        assert_eq!(parse_key_name("arrow_up").unwrap(), KeyEvent::ArrowUp);
        assert_eq!(parse_key_name("arrow_down").unwrap(), KeyEvent::ArrowDown);
        assert_eq!(parse_key_name("arrow_left").unwrap(), KeyEvent::ArrowLeft);
        assert_eq!(parse_key_name("arrow_right").unwrap(), KeyEvent::ArrowRight);
    }

    #[test]
    fn test_parse_key_name_case_insensitive() {
        assert_eq!(parse_key_name("Tab").unwrap(), KeyEvent::Tab);
        assert_eq!(parse_key_name("TAB").unwrap(), KeyEvent::Tab);
        assert_eq!(parse_key_name("CTRL+SPACE").unwrap(), KeyEvent::CtrlSpace);
        assert_eq!(parse_key_name("CTRL+/").unwrap(), KeyEvent::CtrlSlash);
        assert_eq!(parse_key_name("Arrow_Up").unwrap(), KeyEvent::ArrowUp);
        assert_eq!(parse_key_name("ESCAPE").unwrap(), KeyEvent::Escape);
    }

    #[test]
    fn test_parse_key_name_trims_whitespace() {
        assert_eq!(parse_key_name("  tab  ").unwrap(), KeyEvent::Tab);
        assert_eq!(parse_key_name(" ctrl+space ").unwrap(), KeyEvent::CtrlSpace);
    }

    #[test]
    fn test_parse_key_name_unknown_errors() {
        assert!(parse_key_name("f0").is_err());
        assert!(parse_key_name("f13").is_err());
        assert!(parse_key_name("alt+").is_err());
        assert!(parse_key_name("alt+ab").is_err());
        assert!(parse_key_name("alt+ż").is_err());
        // Indistinguishable from CSI and OSC.
        assert!(parse_key_name("alt+[").is_err());
        assert!(parse_key_name("alt+]").is_err());
        assert!(parse_key_name("").is_err());
        assert!(parse_key_name("banana").is_err());
        assert!(parse_key_name("ctrl+1").is_err());
        assert!(parse_key_name("ctrl+").is_err());
    }

    #[test]
    fn test_parse_key_name_ctrl_letters() {
        assert_eq!(parse_key_name("ctrl+a").unwrap(), KeyEvent::Ctrl('a'));
        assert_eq!(parse_key_name("ctrl+e").unwrap(), KeyEvent::Ctrl('e'));
        assert_eq!(parse_key_name("ctrl+n").unwrap(), KeyEvent::Ctrl('n'));
        assert_eq!(parse_key_name("ctrl+p").unwrap(), KeyEvent::Ctrl('p'));
        assert_eq!(parse_key_name("Ctrl+X").unwrap(), KeyEvent::Ctrl('x'));
    }

    #[test]
    fn test_parse_key_name_rejects_signal_keys() {
        assert!(parse_key_name("ctrl+c").is_err());
        assert!(parse_key_name("ctrl+d").is_err());
        assert!(parse_key_name("ctrl+z").is_err());
        assert!(parse_key_name("ctrl+s").is_err());
        assert!(parse_key_name("ctrl+q").is_err());
        // Case-insensitive: uppercase input hits same deny-list
        assert!(parse_key_name("CTRL+C").is_err());
        assert!(parse_key_name("Ctrl+Z").is_err());
    }

    #[test]
    fn test_parse_key_name_rejects_aliased_keys() {
        assert!(parse_key_name("ctrl+i").is_err());
        assert!(parse_key_name("ctrl+m").is_err());
        assert!(parse_key_name("CTRL+I").is_err());
    }

    #[test]
    fn test_parse_key_name_ctrl_multi_char_error() {
        let err = parse_key_name("ctrl+ab").unwrap_err();
        assert!(
            err.to_string().contains("single letter"),
            "should mention 'single letter': {err}"
        );
        let err = parse_key_name("ctrl+1").unwrap_err();
        assert!(
            err.to_string().contains("single letter"),
            "should mention 'single letter' for digits: {err}"
        );
    }

    // --- Keybindings tests ---

    #[test]
    fn test_keybindings_from_default_config() {
        let config = gc_config::KeybindingsConfig::default();
        let kb = Keybindings::from_config(&config).unwrap();
        assert_eq!(kb, Keybindings::default());
    }

    #[test]
    fn test_keybindings_from_custom_config() {
        let config = gc_config::KeybindingsConfig {
            accept: "enter".into(),
            accept_and_enter: "tab".into(),
            dismiss: "backspace".into(),
            navigate_up: "ctrl+space".into(),
            navigate_down: "arrow_right".into(),
            trigger: "tab".into(),
            ..Default::default()
        };
        let kb = Keybindings::from_config(&config).unwrap();
        assert_eq!(kb.accept, KeyEvent::Enter.into());
        assert_eq!(kb.accept_and_enter, KeyEvent::Tab.into());
        assert_eq!(kb.dismiss, KeyEvent::Backspace.into());
        assert_eq!(kb.navigate_up, KeyEvent::CtrlSpace.into());
        assert_eq!(kb.navigate_down, KeyEvent::ArrowRight.into());
        assert_eq!(kb.trigger, KeyEvent::Tab.into());
    }

    #[test]
    fn test_keybindings_from_config_invalid_key() {
        let config = gc_config::KeybindingsConfig {
            accept: "nonexistent".into(),
            ..gc_config::KeybindingsConfig::default()
        };
        assert!(Keybindings::from_config(&config).is_err());
    }

    #[test]
    fn test_parse_key_name_chords() {
        for (name, chord) in [
            ("shift+tab", Chord::ShiftTab),
            ("Alt+F", Chord::Alt('f')),
            ("alt+.", Chord::Alt('.')),
            ("alt+space", Chord::Alt(' ')),
            ("alt+enter", Chord::Alt('\r')),
            ("alt+backspace", Chord::Alt('\x7F')),
            ("alt+arrow_up", Chord::AltArrow(ArrowDir::Up)),
            ("ctrl+arrow_right", Chord::CtrlArrow(ArrowDir::Right)),
            ("f1", Chord::F(1)),
            ("F12", Chord::F(12)),
        ] {
            assert_eq!(
                parse_key_name(name).unwrap(),
                KeyEvent::Chord(chord, Vec::new()),
                "{name}"
            );
        }
        assert_eq!(parse_key_name("page_up").unwrap(), KeyEvent::PageUp);
        assert_eq!(parse_key_name("end").unwrap(), KeyEvent::End);
    }

    // --- Raw input tests: stdin bytes in, shell bytes out ---

    /// Feed `reads` through the input path like Task A and collect what the
    /// shell receives.
    fn forwarded(handler: &mut InputHandler, reads: &[&[u8]], buffer: &str) -> Vec<u8> {
        let parser = parser_with_buffer(buffer);
        let mut keys = crate::input::KeyParser::new();
        let mut out = Vec::new();
        for read in reads {
            for key in keys.parse(read) {
                out.extend(handler.process_key(&key, &parser, &mut Vec::new()));
            }
        }
        out
    }

    fn keybindings(toml: &str) -> Keybindings {
        let config: gc_config::GhostConfig =
            toml::from_str(&format!("[keybindings]\n{toml}")).unwrap();
        Keybindings::from_config(&config.keybindings).unwrap()
    }

    /// Keys no default binding uses, in legacy and kitty-protocol encodings,
    /// and sequences that are not keys at all.
    const UNBOUND_SEQUENCES: &[&[u8]] = &[
        b"\x1b[Z",
        b"\x1ba",
        b"\x1b.",
        b"\x1b\r",
        b"\x1b\x7f",
        b"\x1b\x1b",
        "\x1bż".as_bytes(),
        b"\x1b[1;5A",
        b"\x1b[1;3D",
        b"\x1b[1;6C",
        b"\x1b[1;5:1C",
        b"\x1bOP",
        b"\x1b[11~",
        b"\x1b[24~",
        b"\x1b[1;2P",
        b"\x1b[3~",
        b"\x1b[27u",
        b"\x1b[9;2u",
        b"\x1b[97;3u",
        b"\x1b[97:65;4:3u",
        b"\x1b[?1u",
        b"\x1b[<0;10;5M",
        b"\x1b[I",
        b"\x1b[200~",
        b"\x1b[ q",
        b"\x1b[12\x1b[99z",
        "\u{17c}\u{f8ff}".as_bytes(),
    ];

    #[test]
    fn closed_popup_forwards_every_byte_however_reads_split() {
        // Bound or not, only `trigger` works while the popup is closed.
        let kb = keybindings(
            "accept = [\"tab\", \"shift+tab\", \"alt+a\"]\nfirst = \"f1\"\nlast = \"ctrl+arrow_up\"",
        );
        let bound: &[&[u8]] = &[b"\t", b"\r", b"\x1b[A", b"\x1bOB", b"\x1b[H", b"\x1b[6~"];
        for seq in UNBOUND_SEQUENCES.iter().chain(bound) {
            let mut input = b"x".to_vec();
            input.extend_from_slice(seq);
            input.extend_from_slice(b"y\r");
            for split in 0..=input.len() {
                let (a, b) = input.split_at(split);
                let mut handler = make_handler().with_keybindings(kb.clone());
                assert_eq!(
                    forwarded(&mut handler, &[a, b], ""),
                    input,
                    "{seq:?} split at {split}"
                );
            }
        }
    }

    #[test]
    fn open_popup_forwards_unbound_sequences_verbatim() {
        for seq in UNBOUND_SEQUENCES {
            // A read that ends right after ESC is an Escape key press, which
            // the popup consumes.
            for split in (0..=seq.len()).filter(|&n| n == 0 || seq[n - 1] != 0x1B) {
                let (a, b) = seq.split_at(split);
                let mut handler = make_visible_handler(numbered_suggestions(3));
                assert_eq!(
                    forwarded(&mut handler, &[a, b], ""),
                    *seq,
                    "{seq:?} split at {split}"
                );
                assert!(!handler.visible, "{seq:?}");
            }
        }
    }

    #[test]
    fn escape_then_a_key_is_two_keys_when_read_separately() {
        let mut handler = make_visible_handler(numbered_suggestions(3))
            .with_keybindings(keybindings("navigate_down = \"alt+a\""));
        assert_eq!(forwarded(&mut handler, &[b"\x1b", b"a"], ""), b"a");
        assert!(!handler.visible);

        let mut handler = make_visible_handler(numbered_suggestions(3))
            .with_keybindings(keybindings("navigate_down = \"alt+a\""));
        assert_eq!(forwarded(&mut handler, &[b"\x1ba"], ""), b"");
        assert_eq!(handler.overlay.selected, Some(0));
    }

    #[test]
    fn several_keys_run_one_action_in_any_encoding() {
        let kb = keybindings(
            "navigate_down = [\"arrow_down\", \"f1\", \"ctrl+arrow_down\", \"shift+tab\"]",
        );
        let mut handler = make_visible_handler(numbered_suggestions(9)).with_keybindings(kb);
        let reads: &[&[u8]] = &[
            b"\x1b[B",
            b"\x1bOB",
            b"\x1bOP",
            b"\x1b[11~",
            b"\x1b[1;",
            b"5B",
            b"\x1b[Z",
        ];
        assert_eq!(forwarded(&mut handler, reads, ""), b"");
        assert_eq!(handler.overlay.selected, Some(5));
    }

    #[test]
    fn page_and_edge_keys_can_be_rebound_and_unbound() {
        let kb = keybindings("last = \"alt+>\"\nfirst = []\npage_down = \"ctrl+f\"");
        let mut handler = make_visible_handler(numbered_suggestions(30)).with_keybindings(kb);
        assert_eq!(forwarded(&mut handler, &[b"\x1b>"], ""), b"");
        assert_eq!(handler.overlay.selected, Some(29));
        // Home no longer navigates: it closes the popup and reaches the shell.
        assert_eq!(forwarded(&mut handler, &[b"\x1b[1~"], ""), b"\x1b[1~");
        assert!(!handler.visible);
    }

    #[test]
    fn wrap_navigation_wraps_both_ways() {
        let mut handler = make_visible_handler(numbered_suggestions(3));
        forwarded(&mut handler, &[b"\x1b[A"], "");
        assert_eq!(handler.overlay.selected, None, "off by default");
        handler.set_wrap_navigation(true);
        forwarded(&mut handler, &[b"\x1b[A"], "");
        assert_eq!(handler.overlay.selected, Some(2));
        forwarded(&mut handler, &[b"\x1b[B"], "");
        assert_eq!(handler.overlay.selected, Some(0));
    }

    fn suggestion(text: &str, kind: SuggestionKind) -> Suggestion {
        Suggestion {
            text: text.to_string(),
            kind,
            ..Default::default()
        }
    }

    fn common_prefix(suggestions: Vec<Suggestion>, buffer: &str) -> (Vec<u8>, InputHandler) {
        let mut handler = make_visible_handler(suggestions)
            .with_keybindings(keybindings("accept_common_prefix = \"shift+tab\""));
        let out = forwarded(&mut handler, &[b"\x1b[Z"], buffer);
        (out, handler)
    }

    #[test]
    fn accept_common_prefix_extends_the_typed_word() {
        let subcommands = |texts: &[&str]| -> Vec<Suggestion> {
            texts
                .iter()
                .map(|t| suggestion(t, SuggestionKind::Subcommand))
                .collect()
        };
        // The fuzzy match and the history line don't shorten the prefix.
        let mut list = subcommands(&["cherry", "cherry-pick", "branch-e"]);
        list.push(suggestion("chmod +x a", SuggestionKind::History));
        let (out, handler) = common_prefix(list, "git ch");
        assert_eq!(out, b"\x7f\x7fcherry");
        assert!(!handler.visible);
        assert!(handler.has_pending_trigger(), "the popup must come back");

        // Nothing to add: the key is swallowed and the popup stays.
        let (out, handler) = common_prefix(subcommands(&["cherry", "checkout"]), "git che");
        assert_eq!(out, b"");
        assert!(handler.visible);

        // Case is corrected when only a case-insensitive match exists.
        let (out, _) = common_prefix(subcommands(&["README.md"]), "git read");
        assert_eq!(out, b"\x7f\x7f\x7f\x7fREADME.md");
    }

    #[test]
    fn accept_common_prefix_escapes_paths() {
        let files = || {
            vec![
                suggestion("My Files/", SuggestionKind::Directory),
                suggestion("My Fonts/", SuggestionKind::Directory),
            ]
        };
        let (out, _) = common_prefix(files(), "cat My");
        assert_eq!(out, b"\x7f\x7fMy\\ F");
        let (out, _) = common_prefix(files(), "cat 'My");
        assert_eq!(out, b"\x7f\x7fMy F");
    }

    #[test]
    fn accept_keys_without_suggestions_reach_the_shell() {
        let mut handler = make_visible_handler(vec![]).with_keybindings(keybindings(
            "accept_common_prefix = \"shift+tab\"\naccept_word = \"alt+f\"",
        ));
        assert_eq!(forwarded(&mut handler, &[b"\x1b[Z"], ""), b"\x1b[Z");
        handler.visible = true;
        assert_eq!(forwarded(&mut handler, &[b"\x1bf"], ""), b"\x1bf");
    }

    #[test]
    fn accept_word_walks_the_selected_suggestion() {
        let list = || {
            vec![
                suggestion("feature/other", SuggestionKind::GitBranch),
                suggestion("feature/config-tui", SuggestionKind::GitBranch),
            ]
        };
        let mut handler =
            make_visible_handler(list()).with_keybindings(keybindings("accept_word = \"alt+f\""));
        handler.overlay.selected = Some(1);
        assert_eq!(
            forwarded(&mut handler, &[b"\x1bf"], "git switch fe"),
            b"\x7f\x7ffeature/"
        );
        assert!(handler.has_pending_trigger());

        // The next popup has the same suggestion selected again.
        handler.replace_suggestions_and_reset_overlay(list());
        handler.visible = true;
        assert_eq!(handler.overlay.selected, Some(1));
        let mut expected = vec![0x7F; "feature/".len()];
        expected.extend_from_slice(b"feature/config");
        assert_eq!(
            forwarded(&mut handler, &[b"\x1bf"], "git switch feature/"),
            expected
        );

        // Any other key forgets it.
        forwarded(&mut handler, &[b"x"], "");
        handler.replace_suggestions_and_reset_overlay(list());
        assert_eq!(handler.overlay.selected, None);
    }

    #[test]
    fn accept_word_uses_the_top_suggestion_and_finishes_it() {
        let history = vec![suggestion("cargo build --release", SuggestionKind::History)];
        for (buffer, typed) in [
            ("ca", &b"rgo"[..]),
            ("cargo", b" build"),
            ("cargo build", b" --release"),
        ] {
            let mut handler = make_visible_handler(history.clone())
                .with_keybindings(keybindings("accept_word = \"alt+f\""));
            assert_eq!(forwarded(&mut handler, &[b"\x1bf"], buffer), typed);
            assert_eq!(handler.word_accept_target, None, "nothing was selected");
        }

        let mut handler = make_visible_handler(vec![command_suggestion("commit", None)])
            .with_keybindings(keybindings("accept_word = \"alt+f\""));
        let out = forwarded(&mut handler, &[b"\x1bf"], "git commit");
        assert!(out.ends_with(b"commit "), "{out:?}");
        assert!(!handler.visible);
    }

    fn accept_word_bytes(suggestion: Suggestion, buffer: &str) -> Vec<u8> {
        let mut handler = make_visible_handler(vec![suggestion])
            .with_keybindings(keybindings("accept_word = \"alt+f\""));
        handler.overlay.selected = Some(0);
        forwarded(&mut handler, &[b"\x1bf"], buffer)
    }

    /// The shell runs the line at a carriage return, so a file name with one
    /// must not reach it through a partial accept either.
    #[test]
    fn partial_accepts_never_type_a_control_character() {
        let evil = || suggestion("a\rid\r", SuggestionKind::FilePath);
        let (out, _) = common_prefix(vec![evil()], "cat ");
        assert_eq!(out, b"");
        // Only the harmless part before the carriage return.
        assert_eq!(accept_word_bytes(evil(), "cat "), b"a");
        assert_eq!(accept_word_bytes(evil(), "cat a"), b"");

        let sibling = suggestion("ab", SuggestionKind::FilePath);
        let (out, _) = common_prefix(vec![evil(), sibling], "cat ");
        assert_eq!(out, b"a");

        for history in ["echo a\rid\r", "echo a\nid"] {
            let history = || suggestion(history, SuggestionKind::History);
            assert_eq!(accept_word_bytes(history(), "echo"), b" a");
            assert_eq!(accept_word_bytes(history(), "echo a"), b"");
        }
        let history = suggestion("\rid", SuggestionKind::History);
        assert_eq!(accept_word_bytes(history, "x"), b"");
    }

    #[test]
    fn partial_accepts_escape_git_refs() {
        let branch = |name| suggestion(name, SuggestionKind::GitBranch);
        let (out, _) = common_prefix(vec![branch("x;id")], "git switch ");
        assert_eq!(out, br"x\;id");
        assert_eq!(accept_word_bytes(branch("x;id"), "git switch "), b"x");
        let out = accept_word_bytes(branch("x;id"), "git switch x");
        assert_eq!(out, b"\x7fx\\;id");
    }

    /// The part being typed may not show the character that makes the whole
    /// value unsafe.
    #[test]
    fn partial_accepts_escape_like_the_whole_value() {
        let value = |text: &str| Suggestion {
            source: SuggestionSource::Script,
            ..suggestion(text, SuggestionKind::ProviderValue)
        };
        let (out, _) = common_prefix(vec![value("a b;x"), value("a b-y")], "tool ");
        assert_eq!(out, br"a\ b");
        let (out, _) = common_prefix(vec![value("a b-x"), value("a b-y")], "tool ");
        assert_eq!(out, b"a b-");
    }

    #[test]
    fn next_word_len_steps() {
        for (text, word) in [
            ("--release", "--release"),
            ("--output=json", "--output="),
            ("src/bin", "src/"),
            (".git/hooks", ".git/"),
            ("../", "../"),
            ("zażółć gęślą", "zażółć"),
        ] {
            assert_eq!(&text[..next_word_len(text)], word);
        }
    }

    #[test]
    fn toggle_detail_shows_and_hides_the_description_box() {
        let long = "a description far too long for the row it is shown in ".repeat(4);
        let mut handler = make_selected_handler(command_suggestion("item", Some(&long)))
            .with_keybindings(keybindings("toggle_detail = \"f1\""));
        handler.last_layout = None;
        let parser = parser_with_buffer("");
        let f1 = KeyEvent::Chord(Chord::F(1), b"\x1bOP".to_vec());

        assert!(handler
            .process_key(&f1, &parser, &mut Vec::new())
            .is_empty());
        let ticket = handler.overlay_write_ticket();
        handler.commit_overlay_write(ticket);
        assert!(handler.last_detail_layout.is_some());

        handler.process_key(&f1, &parser, &mut Vec::new());
        let ticket = handler.overlay_write_ticket();
        handler.commit_overlay_write(ticket);
        assert!(handler.last_detail_layout.is_none());
        assert!(handler.visible);
    }

    /// Draw the popup, committed, and return what was written.
    fn draw(handler: &mut InputHandler) -> String {
        let mut out = Vec::new();
        handler.render_at(&mut out, 5, 0, 24, 120);
        handler.commit_overlay_write(handler.overlay_write_ticket());
        String::from_utf8(out).unwrap()
    }

    /// Two files in a directory, the first selected, with previews on.
    fn preview_handler(dir: &std::path::Path) -> InputHandler {
        std::fs::write(dir.join("a.txt"), "ALPHA\n\x1b]0;evil\x07ONE\n").unwrap();
        std::fs::write(dir.join("b.txt"), "BRAVO\n").unwrap();
        let file = |name: &str| Suggestion {
            text: name.into(),
            kind: gc_suggest::SuggestionKind::FilePath,
            ..Default::default()
        };
        let mut handler = make_visible_handler(vec![file("a.txt"), file("b.txt")])
            .with_description_box(DescriptionBoxMode::Side, 60, 5, 5);
        handler.configure_previews(&gc_config::PopupConfig {
            preview: true,
            ..Default::default()
        });
        handler.suggest_cwd = dir.to_path_buf();
        handler.overlay.selected = Some(0);
        handler
    }

    /// Wait for the wake-up, then do what the proxy does.
    async fn redraw_when_woken(handler: &mut InputHandler) -> String {
        let notify = handler.detail_redraw_notify();
        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("the preview should wake the redraw loop");
        handler.clear_detail_debounce_pending();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 120)));
        parser.lock().unwrap().process_bytes(b"\x1b[6;1H");
        let mut out = Vec::new();
        handler.render_for_detail_redraw(&parser, &mut out);
        handler.commit_overlay_write(handler.overlay_write_ticket());
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn a_preview_appears_once_loaded_and_follows_the_selection() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut handler = preview_handler(dir.path());

        assert!(!draw(&mut handler).contains("ALPHA"));
        assert!(handler.last_detail_layout.is_none());

        let out = redraw_when_woken(&mut handler).await;
        assert!(out.contains("ALPHA"), "{out:?}");
        assert!(out.contains("]0;evilONE"), "{out:?}");
        assert!(!out.contains("\x1b]"), "{out:?}");
        assert_eq!(handler.last_detail_layout.as_ref().unwrap().height, 2);

        handler.overlay.selected = Some(1);
        // The old one stays until the new one is there.
        assert!(draw(&mut handler).contains("ALPHA"));
        let mut out = redraw_when_woken(&mut handler).await;
        if !out.contains("BRAVO") {
            // That was the timer.
            out = redraw_when_woken(&mut handler).await;
        }
        assert!(out.contains("BRAVO"), "{out:?}");
        assert!(!out.contains("ALPHA"), "{out:?}");

        handler.dismiss(&mut Vec::new());
        handler.commit_overlay_write(handler.overlay_write_ticket());
        assert!(handler.last_detail_layout.is_none());
    }

    #[tokio::test]
    async fn without_previews_no_box_is_drawn_for_a_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut handler = preview_handler(dir.path());
        handler.configure_previews(&gc_config::PopupConfig::default());
        draw(&mut handler);
        let notify = handler.detail_redraw_notify();
        let woken = tokio::time::timeout(std::time::Duration::from_millis(100), notify.notified());
        assert!(woken.await.is_err());
        assert!(handler.last_detail_layout.is_none());
    }

    // --- Custom keybinding behavior test ---

    #[test]
    fn test_custom_keybinding_trigger() {
        let kb = Keybindings {
            trigger: KeyEvent::Tab.into(), // Tab triggers instead of Ctrl+Space
            ..Keybindings::default()
        };
        let mut handler = make_handler().with_keybindings(kb);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();

        // Tab should now act as trigger when popup is hidden
        handler.process_key(&KeyEvent::Tab, &parser, &mut buf);
        // Tab triggers immediately (like CtrlSpace normally does)
        assert!(!handler.has_pending_trigger());

        // CtrlSpace should pass through as raw bytes since it's no longer trigger
        let result = handler.process_key(&KeyEvent::CtrlSpace, &parser, &mut buf);
        assert_eq!(result, vec![0x00]);
    }

    // --- update_config tests ---

    #[test]
    fn test_update_config_changes_theme() {
        let mut handler = make_handler();
        // Default theme uses \x1b[7m for selected (reverse video)
        assert_eq!(handler.theme.selected_on, b"\x1b[7m".to_vec());

        let new_theme = PopupTheme {
            selected_on: vec![0x1B, b'[', b'1', b'm'],
            description_on: vec![0x1B, b'[', b'2', b'm'],
            feedback_loading_on: vec![0x1B, b'[', b'2', b'm'],
            feedback_empty_on: vec![0x1B, b'[', b'2', b'm'],
            feedback_error_on: vec![0x1B, b'[', b'3', b'1', b'm'],
            danger_on: vec![0x1B, b'[', b'3', b'1', b'm'],
            match_highlight_on: vec![0x1B, b'[', b'4', b'm'],
            item_text_on: vec![],
            scrollbar_on: vec![0x1B, b'[', b'2', b'm'],
            border_on: vec![0x1B, b'[', b'2', b'm'],
            git_modified_on: vec![],
            git_staged_on: vec![],
            git_untracked_on: vec![],
            git_conflicted_on: vec![],
            borders: true,
            spinner: true,
            show_provider_errors: false,
            ..PopupTheme::default()
        };

        handler.update_config(
            new_theme,
            Keybindings::default(),
            &[' ', '/'],
            15,
            1200,
            true,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false,
        );

        assert_eq!(handler.theme.selected_on, vec![0x1B, b'[', b'1', b'm']);
        assert_eq!(handler.theme.description_on, vec![0x1B, b'[', b'2', b'm']);
    }

    #[test]
    fn test_update_config_changes_keybindings() {
        let mut handler = make_handler();

        let new_kb = Keybindings {
            accept: KeyEvent::Enter.into(),
            accept_and_enter: KeyEvent::Tab.into(),
            dismiss: KeyEvent::Backspace.into(),
            navigate_up: KeyEvent::CtrlSpace.into(),
            navigate_down: KeyEvent::ArrowRight.into(),
            trigger: KeyEvent::Tab.into(),
            ..Keybindings::default()
        };

        handler.update_config(
            PopupTheme::default(),
            new_kb.clone(),
            &[' ', '/'],
            10,
            1200,
            true,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false,
        );

        assert_eq!(handler.keybindings, new_kb);
    }

    #[test]
    fn test_update_config_changes_max_visible() {
        let mut handler = make_handler();

        handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &['@', '#'],
            20,
            1200,
            true,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false,
        );

        assert_eq!(handler.max_visible, 20);
    }

    #[test]
    fn test_update_config_changes_trigger_chars() {
        let mut handler = make_handler();

        handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &['@', '#', '!'],
            10,
            1200,
            true,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false,
        );

        assert_eq!(handler.trigger_chars, vec!['@', '#', '!']);
    }

    #[test]
    fn test_update_config_changes_popup_and_detail_knobs() {
        let mut handler = make_handler();

        handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/'],
            12,
            1200,
            true,
            35,
            120,
            DescriptionBoxMode::Side,
            90,
            7,
            0,
            80,
            false,
        );

        assert_eq!(handler.min_popup_width, 35);
        assert_eq!(handler.max_popup_width, 120);
        assert_eq!(handler.detail_box_mode, DescriptionBoxMode::Side);
        assert_eq!(handler.detail_box_max_width, 90);
        assert_eq!(handler.detail_box_lines, 7);
        assert_eq!(handler.detail_box_debounce_ms, 0);
    }

    /// Side→Side reloads (e.g. shrinking `detail_box_max_width` or
    /// `detail_box_lines`) must NOT stage a detail-box cleanup. Only the
    /// Side→Off transition tears down the existing rectangle; otherwise the
    /// next render naturally redraws the box at its new size and any old
    /// stray cells get overwritten there. This test guards that the
    /// non-cleanup branch in `update_config` stays put.
    #[test]
    fn test_update_config_side_to_side_with_new_size_does_not_stage_cleanup() {
        let mut handler = make_selected_handler(command_suggestion(
            "checkout",
            Some("long description already visible in the detail box"),
        ))
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        handler.last_detail_layout = Some(DetailLayout {
            start_row: 5,
            start_col: 24,
            width: 30,
            height: 3,
            position: gc_overlay::DetailPosition::SideRight,
        });

        let cleanup = handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/'],
            10,
            1200,
            true,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Side,
            30,
            3,
            0,
            80,
            false,
        );

        assert!(
            cleanup.is_empty(),
            "Side→Side reload must not emit any cleanup bytes: {:?}",
            String::from_utf8_lossy(&cleanup)
        );
        assert!(
            handler.last_detail_layout.is_some(),
            "Side→Side must keep the committed detail layout — no clear is needed",
        );
        let ticket = handler.overlay_write_ticket();
        assert!(
            ticket.cleanup_token.is_none(),
            "Side→Side must not stage an overlay cleanup token",
        );

        // Field updates still landed.
        assert_eq!(handler.detail_box_mode, DescriptionBoxMode::Side);
        assert_eq!(handler.detail_box_max_width, 30);
        assert_eq!(handler.detail_box_lines, 3);
        assert_eq!(handler.detail_box_debounce_ms, 0);
    }

    #[test]
    fn test_update_config_clears_visible_detail_box_when_disabled() {
        let mut handler = make_selected_handler(command_suggestion(
            "checkout",
            Some("long description already visible in the detail box"),
        ))
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        handler.last_detail_layout = Some(DetailLayout {
            start_row: 5,
            start_col: 24,
            width: 30,
            height: 3,
            position: gc_overlay::DetailPosition::SideRight,
        });
        handler.detail_debounce.displayed_idx = Some(0);
        handler.detail_debounce.last_change_at = Some(Instant::now());
        handler.detail_debounce.pending = true;
        let before_epoch = handler.output_epoch();

        let cleanup = handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/'],
            10,
            1200,
            true,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false,
        );

        let output = String::from_utf8_lossy(&cleanup);
        assert!(
            output.contains("\x1b[6;25H"),
            "disabling the detail box must clear its old rectangle: {output:?}"
        );
        handler.commit_overlay_write(handler.overlay_write_ticket());
        assert!(handler.last_detail_layout.is_none());
        assert_eq!(handler.detail_debounce.displayed_idx, None);
        assert_eq!(handler.detail_debounce.last_change_at, None);
        assert!(!handler.detail_debounce.pending);
        assert!(handler.output_epoch() > before_epoch);
    }

    #[test]
    fn test_update_config_stages_detail_cleanup_until_overlay_write_ack() {
        let mut handler = make_selected_handler(command_suggestion(
            "checkout",
            Some("long description already visible in the detail box"),
        ))
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        handler.last_detail_layout = Some(DetailLayout {
            start_row: 5,
            start_col: 24,
            width: 30,
            height: 3,
            position: gc_overlay::DetailPosition::SideRight,
        });
        handler.detail_debounce.displayed_idx = Some(0);
        handler.detail_debounce.last_change_at = Some(Instant::now());
        handler.detail_debounce.pending = true;

        let cleanup = handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/'],
            10,
            1200,
            true,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false,
        );

        let output = String::from_utf8_lossy(&cleanup);
        assert!(
            output.contains("\x1b[6;25H"),
            "disabling the detail box must stage a clear for its old rectangle: {output:?}"
        );
        assert!(
            handler.last_detail_layout.is_some(),
            "detail layout ownership must remain committed until cleanup bytes are written"
        );
        assert_eq!(handler.detail_debounce.displayed_idx, None);
        assert_eq!(handler.detail_debounce.last_change_at, None);
        assert!(!handler.detail_debounce.pending);

        let ticket = handler.overlay_write_ticket();
        assert!(
            ticket.cleanup_token.is_some(),
            "config cleanup must be acknowledged through the overlay write token"
        );
        handler.commit_overlay_write(ticket);
        assert!(
            handler.last_detail_layout.is_none(),
            "acknowledged cleanup should release the committed detail layout"
        );
        assert!(
            handler.last_layout.is_some(),
            "detail-only cleanup must not release the still-visible main popup layout"
        );

        let mut dismiss = Vec::new();
        handler.dismiss(&mut dismiss);
        let dismiss_output = String::from_utf8_lossy(&dismiss);
        assert!(
            dismiss_output.contains("\x1b[6;1H"),
            "main popup must remain clearable after detail-only cleanup: {dismiss_output:?}"
        );
    }

    // --- auto_trigger tests ---

    #[test]
    fn test_auto_trigger_false_suppresses_trigger_on_space() {
        let mut handler = make_handler().with_auto_trigger(false);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.process_key(&KeyEvent::Printable(' '), &parser, &mut buf);
        assert!(!handler.has_pending_trigger());
    }

    #[test]
    fn test_auto_trigger_false_allows_manual_trigger() {
        let mut handler = make_handler().with_auto_trigger(false);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.process_key(&KeyEvent::CtrlSlash, &parser, &mut buf);
        // Manual trigger fires immediately — not gated by auto_trigger
        assert!(!handler.has_pending_trigger());
    }

    #[test]
    fn test_auto_trigger_false_suppresses_trigger_on_all_auto_chars() {
        let mut handler = make_handler().with_auto_trigger(false);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        for c in [' ', '/', '-', '.'] {
            handler.process_key(&KeyEvent::Printable(c), &parser, &mut buf);
            assert!(
                !handler.has_pending_trigger(),
                "auto_trigger=false should suppress trigger on '{c}'"
            );
        }
    }

    #[test]
    fn test_update_config_sets_auto_trigger_false() {
        let mut handler = make_handler();
        assert!(handler.auto_trigger_enabled());

        handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/', '-', '.'],
            10,
            1200,
            false,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false,
        );

        assert!(!handler.auto_trigger_enabled());
    }

    #[test]
    fn test_update_config_dismisses_popup_on_auto_trigger_disable() {
        let suggestion = Suggestion {
            text: "test".into(),
            ..Default::default()
        };
        let mut handler = make_visible_handler(vec![suggestion]);
        assert!(handler.visible);
        assert!(handler.auto_trigger_enabled());

        let cleanup = handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/', '-', '.'],
            10,
            1200,
            false,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false,
        );

        assert!(!handler.visible);
        assert!(!handler.auto_trigger_enabled());
        assert!(!cleanup.is_empty(), "should emit popup clear sequences");
        assert!(handler.dynamic_rx.is_none(), "dynamic_rx must be cleared");
        assert!(handler.dynamic_ctx.is_none(), "dynamic_ctx must be cleared");
        assert!(
            handler.dynamic_task.is_none(),
            "dynamic_task must be cleared"
        );
    }

    #[test]
    fn test_update_config_clears_pending_trigger_even_when_not_visible() {
        let mut handler = make_handler();
        // Simulate a pending trigger (debounce timer fired, trigger() hasn't
        // run yet) while the popup is NOT visible.
        handler.trigger_requested = true;
        assert!(!handler.visible);

        let cleanup = handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/', '-', '.'],
            10,
            1200,
            false,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false,
        );

        assert!(
            !handler.has_pending_trigger(),
            "pending trigger must be cancelled"
        );
        assert!(handler.dynamic_task.is_none());
        assert!(handler.dynamic_rx.is_none());
        assert!(handler.dynamic_ctx.is_none());
        // No popup was visible, so no visual cleanup needed.
        assert!(cleanup.is_empty());
    }

    #[test]
    fn test_update_config_keeps_popup_when_auto_trigger_stays_true() {
        let suggestion = Suggestion {
            text: "test".into(),
            ..Default::default()
        };
        let mut handler = make_visible_handler(vec![suggestion]);
        assert!(handler.visible);

        let cleanup = handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/', '-', '.'],
            10,
            1200,
            true,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Off,
            60,
            5,
            80,
            80,
            false,
        );

        assert!(handler.visible);
        assert!(cleanup.is_empty(), "no cleanup when auto_trigger unchanged");
    }

    // --- Debounce suppression tests ---

    #[test]
    fn test_arrow_up_suppresses_debounce() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        assert!(!handler.is_debounce_suppressed());
        handler.process_key(&KeyEvent::ArrowUp, &parser, &mut buf);
        assert!(handler.is_debounce_suppressed());
    }

    #[test]
    fn test_arrow_down_suppresses_debounce() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.process_key(&KeyEvent::ArrowDown, &parser, &mut buf);
        assert!(handler.is_debounce_suppressed());
    }

    #[test]
    fn test_printable_clears_debounce_suppression() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        // Suppress via arrow
        handler.process_key(&KeyEvent::ArrowUp, &parser, &mut buf);
        assert!(handler.is_debounce_suppressed());
        // Clear via typing
        handler.process_key(&KeyEvent::Printable('a'), &parser, &mut buf);
        assert!(!handler.is_debounce_suppressed());
    }

    #[test]
    fn test_terminal_output_dismisses_owned_popup_before_shell_bytes() {
        let mut handler = make_visible_handler(numbered_suggestions(3));
        let mut buf = Vec::new();

        handler.handle_terminal_output(&mut buf, true, 0);

        assert!(!handler.visible);
        assert!(handler.last_layout.is_none());
        let output = String::from_utf8_lossy(&buf);
        assert!(
            output.contains("\x1b[6;1H"),
            "terminal output cleanup should clear the owned popup: {output:?}"
        );
    }

    #[test]
    fn test_terminal_output_preserves_pending_trigger() {
        let mut handler = make_visible_handler(numbered_suggestions(3));
        handler.trigger_requested = true;
        let mut buf = Vec::new();
        let before_epoch = handler.output_epoch();

        handler.handle_terminal_output(&mut buf, true, 0);

        assert!(handler.has_pending_trigger());
        assert!(!handler.visible);
        assert!(handler.last_layout.is_none());
        assert!(handler.output_epoch() > before_epoch);
    }

    #[test]
    fn test_display_dirty_terminal_output_bumps_epoch_without_owned_popup() {
        let mut handler = make_handler();
        let before_epoch = handler.output_epoch();
        let mut buf = Vec::new();

        handler.handle_terminal_output(&mut buf, true, 0);

        assert!(buf.is_empty());
        assert!(
            handler.output_epoch() > before_epoch,
            "display-changing PTY output must invalidate pending overlay buffers"
        );
    }

    #[test]
    fn test_terminal_output_clears_feedback_only_layout_when_not_visible() {
        let mut handler = make_handler();
        handler.feedback = AsyncFeedback::Loading {
            spawned_at: std::time::Instant::now(),
        };
        handler.last_layout = Some(PopupLayout {
            start_row: 5,
            start_col: 0,
            width: 20,
            height: 1,
            scroll_deficit: 0,
        });
        let mut buf = Vec::new();

        handler.handle_terminal_output(&mut buf, true, 0);

        assert!(!buf.is_empty());
        assert!(handler.last_layout.is_none());
        assert!(matches!(handler.feedback, AsyncFeedback::Idle));
    }

    #[test]
    fn test_terminal_scroll_resets_overlay_scroll_deficit_when_hidden() {
        // Shell-side viewport scrolls move the parser's cursor independently
        // of the overlay's bookkeeping. Once a shell scroll lands, the
        // cached deficit no longer corresponds to any real cursor offset
        // (parser saturates at the bottom while the real cursor advances),
        // and carrying it forward causes the next popup to render above the
        // actual cursor row — the bug captured in the
        // `codex/fix-terminal-rendering-corruption` log evidence
        // (`row=79 col=1 screen_rows=35`). Resetting eagerly is the
        // recovery path; a real CPR sync at the next prompt boundary
        // would do the same thing one frame later.
        let mut handler = make_handler();
        handler.overlay_scroll_deficit = 3;
        let mut buf = Vec::new();

        handler.handle_terminal_output(&mut buf, false, 2);

        assert!(buf.is_empty());
        assert_eq!(handler.overlay_scroll_deficit, 0);
    }

    #[test]
    fn test_invalidate_overlay_scroll_deficit_clears_cached_value() {
        let mut handler = make_handler();
        handler.overlay_scroll_deficit = 7;
        handler.invalidate_overlay_scroll_deficit();
        assert_eq!(handler.overlay_scroll_deficit, 0);
    }

    #[test]
    fn test_hidden_terminal_scroll_does_not_create_overlay_scroll_deficit() {
        let mut handler = make_handler();
        let mut buf = Vec::new();

        handler.handle_terminal_output(&mut buf, false, 2);

        assert!(buf.is_empty());
        assert_eq!(handler.overlay_scroll_deficit, 0);
    }

    #[test]
    fn test_render_at_skips_old_clear_when_new_render_scrolls() {
        let mut handler = make_visible_handler(numbered_suggestions(8));
        handler.overlay_scroll_deficit = 4;
        handler.last_layout = Some(PopupLayout {
            start_row: 19,
            start_col: 70,
            width: 10,
            height: 2,
            scroll_deficit: 4,
        });
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 22, 0, 24, 80);

        let output = String::from_utf8_lossy(&buf);
        assert!(
            !output.contains("\x1b[20;71H"),
            "stale clear at old popup coordinates must be skipped before viewport scroll: {output:?}"
        );
        assert!(
            output.contains("\x1b[24;1H"),
            "new render should still scroll from the bottom row: {output:?}"
        );
    }

    #[test]
    fn test_render_at_skips_old_detail_clear_when_new_render_scrolls() {
        let mut handler = make_visible_handler(numbered_suggestions(8));
        handler.overlay_scroll_deficit = 4;
        handler.last_layout = Some(PopupLayout {
            start_row: 19,
            start_col: 70,
            width: 10,
            height: 2,
            scroll_deficit: 4,
        });
        handler.last_detail_layout = Some(DetailLayout {
            start_row: 19,
            start_col: 30,
            width: 10,
            height: 2,
            position: gc_overlay::DetailPosition::SideLeft,
        });
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 22, 0, 24, 80);

        let output = String::from_utf8_lossy(&buf);
        assert!(
            !output.contains("\x1b[20;31H"),
            "stale clear at old detail coordinates must be skipped before viewport scroll: {output:?}"
        );
        assert!(
            output.contains("\x1b[24;1H"),
            "new render should still scroll from the bottom row: {output:?}"
        );
    }

    #[test]
    fn test_render_at_clears_scrolled_old_detail_when_new_selection_has_no_detail() {
        let mut suggestions = numbered_suggestions(8);
        suggestions[0] = command_suggestion("checkout", Some("short"));
        let mut handler = make_visible_handler(suggestions)
            .with_popup_widths(20, 80)
            .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        handler.overlay.selected = Some(0);
        handler.overlay_scroll_deficit = 4;
        handler.last_layout = Some(PopupLayout {
            start_row: 19,
            start_col: 70,
            width: 10,
            height: 2,
            scroll_deficit: 4,
        });
        let old_detail = DetailLayout {
            start_row: 19,
            start_col: 30,
            width: 10,
            height: 2,
            position: gc_overlay::DetailPosition::SideLeft,
        };
        handler.last_detail_layout = Some(old_detail.clone());
        let additional_scroll = popup_additional_scroll_deficit(
            &handler.suggestions,
            22,
            24,
            80,
            handler.max_visible,
            handler.min_popup_width,
            &handler.theme,
            handler.overlay_scroll_deficit,
            &handler.current_feedback_kind(),
        );
        assert!(
            additional_scroll > 0,
            "setup must force a scrolling repaint"
        );
        let shifted_row = old_detail.start_row - additional_scroll;
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 22, 0, 24, 80);

        let output = String::from_utf8_lossy(&buf);
        assert!(
            !output.contains("\x1b[20;31H"),
            "stale clear at pre-scroll detail coordinates must still be skipped: {output:?}"
        );
        let shifted_clear = format!("\x1b[{};{}H", shifted_row + 1, old_detail.start_col + 1);
        assert!(
            output.contains(&shifted_clear),
            "old detail rectangle must be cleared at its post-scroll coordinates: {output:?}"
        );
        handler.commit_overlay_write(handler.overlay_write_ticket());
        assert!(handler.last_detail_layout.is_none());
    }

    /// Cover guard: when `render_at` triggers a viewport scroll AND the
    /// new selection produces a fresh detail layout, the
    /// `clear_detail_box_uncovered_by` pass that erases the *scrolled* old
    /// detail rectangle must spare the freshly-painted new detail. A
    /// regression that drops the conditional `covers.push(new_detail)` would
    /// emit space-fills inside the new detail's columns and visibly clobber
    /// the just-painted box during the same render frame.
    #[test]
    fn test_render_at_scroll_clears_old_detail_but_preserves_new_detail() {
        // Eight suggestions, the first two carrying long descriptions that
        // both overflow the 40-col popup. Eight items beats the available
        // 5 rows below the prior cursor, so the render forces a viewport
        // scroll — the precondition for the cover branch under test.
        let long_desc_a = "MARKER_ALPHA alpha beta gamma delta epsilon zeta eta theta iota kappa \
                           lambda mu nu xi omicron pi rho sigma tau";
        let long_desc_b = "MARKER_BRAVO alpha beta gamma delta epsilon zeta eta theta iota kappa \
                           lambda mu nu xi omicron pi rho sigma tau";
        let mut suggestions = numbered_suggestions(8);
        suggestions[0] = command_suggestion("checkout", Some(long_desc_a));
        suggestions[1] = command_suggestion("commit", Some(long_desc_b));
        let mut handler = make_visible_handler(suggestions)
            .with_popup_widths(20, 40)
            .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        handler.overlay.selected = Some(0);
        handler.overlay_scroll_deficit = 4;
        // Place the prior popup + detail near the bottom so the new render
        // forces a scroll. The old detail spans a wide column range so the
        // shifted clear will straddle the new detail's columns.
        handler.last_layout = Some(PopupLayout {
            start_row: 22,
            start_col: 70,
            width: 40,
            height: 2,
            scroll_deficit: 4,
        });
        let old_detail = DetailLayout {
            start_row: 22,
            start_col: 10,
            width: 60,
            height: 2,
            position: gc_overlay::DetailPosition::SideLeft,
        };
        handler.last_detail_layout = Some(old_detail.clone());

        let additional_scroll = popup_additional_scroll_deficit(
            &handler.suggestions,
            22,
            24,
            120,
            handler.max_visible,
            handler.min_popup_width,
            &handler.theme,
            handler.overlay_scroll_deficit,
            &handler.current_feedback_kind(),
        );
        assert!(
            additional_scroll > 0,
            "setup must force a scrolling repaint so the cover branch runs"
        );
        let shifted_row = old_detail.start_row - additional_scroll;
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 22, 0, 24, 120);

        let output = String::from_utf8_lossy(&buf);
        // (1) Pre-scroll old detail coordinates must not be cleared.
        assert!(
            !output.contains("\x1b[23;11H"),
            "pre-scroll detail coordinates must remain untouched: {output:?}"
        );
        // (2) The new detail content (marker word) must be emitted.
        assert!(
            output.contains("MARKER_ALPHA"),
            "new selection's detail must render before the clear-pass spares it: {output:?}"
        );

        // Commit the staged write so `last_detail_layout` reflects the
        // freshly-painted new detail rectangle.
        handler.commit_overlay_write(handler.overlay_write_ticket());
        let new_detail = handler
            .last_detail_layout
            .as_ref()
            .expect("new selection's detail layout must be retained")
            .clone();

        // The clear pass for the scrolled old detail is the LAST
        // save/restore-cursor block in the buffer (DECSAVE `\x1b7` …
        // DECRESTORE `\x1b8`). Slice it out so the assertions below see
        // only the clear-pass cursor moves, not the new detail's PAINT
        // moves which target the same row.
        let clear_block_start = output
            .rfind("\u{1b}7")
            .expect("buffer must contain a save_cursor at the start of the clear pass");
        let clear_block_end = output[clear_block_start..]
            .find("\u{1b}8")
            .map(|rel| clear_block_start + rel)
            .expect("clear pass must end with a restore_cursor");
        let clear_block = &output[clear_block_start..clear_block_end];

        // (3) The shifted old-detail row IS cleared in at least one column
        // outside both the new popup and the new detail. Locate cursor
        // moves on the shifted row inside the clear block.
        let new_detail_end_col = new_detail.start_col.saturating_add(new_detail.width);
        let shifted_prefix = format!("\x1b[{};", shifted_row + 1);
        let mut shifted_clears: Vec<u16> = Vec::new();
        let mut search_from = 0usize;
        while let Some(idx) = clear_block[search_from..].find(&shifted_prefix) {
            let abs_idx = search_from + idx;
            let col_start = abs_idx + shifted_prefix.len();
            let col_end_off = clear_block[col_start..].find('H');
            if let Some(rel_end) = col_end_off {
                if let Ok(col_one_idx) = clear_block[col_start..col_start + rel_end].parse::<u16>()
                {
                    if col_one_idx > 0 {
                        shifted_clears.push(col_one_idx - 1);
                    }
                }
                search_from = col_start + rel_end + 1;
            } else {
                break;
            }
        }
        assert!(
            !shifted_clears.is_empty(),
            "expected at least one cursor-move on shifted row {shifted_row} (1-indexed \
             {}) inside the clear pass: {clear_block:?}",
            shifted_row + 1
        );
        assert!(
            shifted_clears
                .iter()
                .any(|&c| c < new_detail.start_col || c >= new_detail_end_col),
            "shifted old-detail row must be cleared in at least one column outside \
             the new detail's range [{}, {}); cursor moves seen at cols (0-indexed) \
             {:?}: {clear_block:?}",
            new_detail.start_col,
            new_detail_end_col,
            shifted_clears
        );

        // (4) The clear pass must not emit any cursor move INSIDE the new
        // detail's column range on the shifted old-detail row — that is the
        // exact regression the cover branch protects against.
        for &col in &shifted_clears {
            assert!(
                col < new_detail.start_col || col >= new_detail_end_col,
                "clear pass must not move cursor inside the new detail column range \
                 [{}, {}); found cursor move at 0-indexed col {col} on shifted row \
                 {shifted_row}: {clear_block:?}",
                new_detail.start_col,
                new_detail_end_col
            );
        }
    }

    #[test]
    fn test_render_at_renders_side_description_box_for_long_description() {
        let description = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu";
        let mut handler = make_selected_handler(command_suggestion("checkout", Some(description)))
            .with_popup_widths(20, 40)
            .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 5, 0, 24, 120);

        let output = String::from_utf8_lossy(&buf);
        assert!(
            output.contains("lambda mu"),
            "long description should be emitted in the detail box: {output:?}"
        );
        handler.commit_overlay_write(handler.overlay_write_ticket());
        let layout = handler
            .last_detail_layout
            .as_ref()
            .expect("detail layout should be retained");
        assert_eq!(layout.position, gc_overlay::DetailPosition::SideRight);
    }

    #[test]
    fn test_render_at_stages_detail_layout_until_overlay_write_ack() {
        let description = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu";
        let mut handler = make_selected_handler(command_suggestion("checkout", Some(description)))
            .with_popup_widths(20, 40)
            .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 5, 0, 24, 120);

        assert!(!buf.is_empty());
        assert!(
            handler.last_detail_layout.is_none(),
            "staged render must not commit detail layout before stdout write succeeds"
        );

        handler.commit_overlay_write(handler.overlay_write_ticket());

        let layout = handler
            .last_detail_layout
            .as_ref()
            .expect("acknowledged render should retain detail layout");
        assert_eq!(layout.position, gc_overlay::DetailPosition::SideRight);
    }

    #[tokio::test]
    async fn test_detail_box_selection_debounce_holds_then_catches_up() {
        let desc0 =
            "ALPHADETAIL alpha beta gamma delta epsilon zeta eta theta iota kappa ALPHATAIL";
        let desc1 =
            "BRAVODETAIL alpha beta gamma delta epsilon zeta eta theta iota kappa BRAVOTAIL";
        let mut handler = make_visible_handler(vec![
            command_suggestion("alpha", Some(desc0)),
            command_suggestion("bravo", Some(desc1)),
        ])
        .with_popup_widths(20, 40)
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 200);
        handler.overlay.selected = Some(0);

        let mut first = Vec::new();
        handler.render_at(&mut first, 5, 0, 24, 120);
        handler.commit_overlay_write(handler.overlay_write_ticket());
        let first_output = String::from_utf8_lossy(&first);
        assert!(
            first_output.contains("ALPHADETAIL"),
            "setup should render suggestion 0 detail: {first_output:?}"
        );
        assert_eq!(handler.detail_debounce.displayed_idx, Some(0));

        handler.overlay.selected = Some(1);
        let mut immediate = Vec::new();
        handler.render_at(&mut immediate, 5, 0, 24, 120);
        let immediate_output = String::from_utf8_lossy(&immediate);
        assert!(
            immediate_output.contains("ALPHADETAIL"),
            "in-window render should keep the old detail: {immediate_output:?}"
        );
        assert!(
            !immediate_output.contains("BRAVOTAIL"),
            "in-window render must not emit the new detail yet: {immediate_output:?}"
        );
        assert!(
            handler.detail_debounce.pending,
            "in-window render should schedule a detail redraw wakeup"
        );
        handler.commit_overlay_write(handler.overlay_write_ticket());

        handler.detail_debounce.last_change_at =
            Some(Instant::now() - std::time::Duration::from_millis(250));
        handler.clear_detail_debounce_pending();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 120)));
        {
            let mut p = parser.lock().unwrap();
            p.process_bytes(b"\x1b[6;1H");
        }
        let mut redraw = Vec::new();
        handler.render_for_detail_redraw(&parser, &mut redraw);
        handler.commit_overlay_write(handler.overlay_write_ticket());

        let redraw_output = String::from_utf8_lossy(&redraw);
        assert!(
            redraw_output.contains("BRAVOTAIL"),
            "detail redraw should emit the settled selection detail: {redraw_output:?}"
        );
        assert_eq!(handler.detail_debounce.displayed_idx, Some(1));
    }

    #[tokio::test]
    async fn test_detail_box_debounce_wakeup_notifies_and_redraws_selection() {
        let desc0 = "ALPHAWAKE alpha beta gamma delta epsilon zeta eta theta iota kappa ALPHADONE";
        let desc1 = "BRAVOWAKE alpha beta gamma delta epsilon zeta eta theta iota kappa BRAVODONE";
        let mut handler = make_visible_handler(vec![
            command_suggestion("alpha", Some(desc0)),
            command_suggestion("bravo", Some(desc1)),
        ])
        .with_popup_widths(20, 40)
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 5);
        handler.overlay.selected = Some(0);

        let mut first = Vec::new();
        handler.render_at(&mut first, 5, 0, 24, 120);
        handler.commit_overlay_write(handler.overlay_write_ticket());
        assert_eq!(handler.detail_debounce.displayed_idx, Some(0));

        let notify = handler.detail_redraw_notify();
        let notified = notify.notified();
        handler.overlay.selected = Some(1);
        let mut immediate = Vec::new();
        handler.render_at(&mut immediate, 5, 0, 24, 120);
        handler.commit_overlay_write(handler.overlay_write_ticket());
        assert!(
            handler.detail_debounce.pending,
            "selection-change render should arm the debounce wakeup"
        );

        tokio::time::timeout(std::time::Duration::from_millis(200), notified)
            .await
            .expect("debounce wakeup should notify without a manual state age");

        handler.clear_detail_debounce_pending();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 120)));
        {
            let mut p = parser.lock().unwrap();
            p.process_bytes(b"\x1b[6;1H");
        }
        let mut redraw = Vec::new();
        handler.render_for_detail_redraw(&parser, &mut redraw);
        handler.commit_overlay_write(handler.overlay_write_ticket());

        let redraw_output = String::from_utf8_lossy(&redraw);
        assert!(
            redraw_output.contains("BRAVODONE"),
            "debounce wakeup redraw should emit the settled selection detail: {redraw_output:?}"
        );
        assert_eq!(handler.detail_debounce.displayed_idx, Some(1));
    }

    #[test]
    fn test_detail_box_debounce_zero_repaints_selection_immediately() {
        let desc0 = "ALPHAZERO alpha beta gamma delta epsilon zeta eta theta iota kappa ALPHADONE";
        let desc1 = "BRAVOZERO alpha beta gamma delta epsilon zeta eta theta iota kappa BRAVODONE";
        let mut handler = make_visible_handler(vec![
            command_suggestion("alpha", Some(desc0)),
            command_suggestion("bravo", Some(desc1)),
        ])
        .with_popup_widths(20, 40)
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        handler.overlay.selected = Some(0);

        let mut first = Vec::new();
        handler.render_at(&mut first, 5, 0, 24, 120);
        handler.commit_overlay_write(handler.overlay_write_ticket());
        let first_output = String::from_utf8_lossy(&first);
        assert!(
            first_output.contains("ALPHAZERO"),
            "setup should render item 0 detail: {first_output:?}"
        );

        handler.overlay.selected = Some(1);
        let mut second = Vec::new();
        handler.render_at(&mut second, 5, 0, 24, 120);
        handler.commit_overlay_write(handler.overlay_write_ticket());

        let second_output = String::from_utf8_lossy(&second);
        assert!(
            second_output.contains("BRAVOZERO"),
            "debounce disabled should render item 1 detail immediately: {second_output:?}"
        );
        assert!(
            !second_output.contains("ALPHADONE"),
            "debounce disabled must not keep rendering item 0 detail: {second_output:?}"
        );
        assert!(
            !handler.detail_debounce.pending,
            "debounce disabled must not arm a debounce wakeup"
        );
    }

    #[test]
    fn test_render_at_description_box_off_skips_detail_box() {
        let description = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu";
        let mut handler = make_selected_handler(command_suggestion("checkout", Some(description)))
            .with_popup_widths(20, 40)
            .with_description_box(DescriptionBoxMode::Off, 60, 5, 0);
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 5, 0, 24, 120);

        assert!(handler.last_detail_layout.is_none());
        let output = String::from_utf8_lossy(&buf);
        assert!(
            !output.contains("lambda mu"),
            "off mode must not emit detail-only wrapped text: {output:?}"
        );
    }

    #[test]
    fn test_render_at_skips_detail_box_when_inline_description_fits() {
        let mut handler = make_selected_handler(command_suggestion("checkout", Some("short")))
            .with_popup_widths(20, 80)
            .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 5, 0, 24, 120);

        assert!(handler.last_detail_layout.is_none());
        assert_eq!(handler.detail_debounce.displayed_idx, Some(0));
    }

    #[test]
    fn test_render_at_clears_previous_detail_when_selection_no_longer_needs_box() {
        let mut handler = make_selected_handler(command_suggestion("checkout", Some("short")))
            .with_popup_widths(20, 80)
            .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        handler.last_detail_layout = Some(DetailLayout {
            start_row: 5,
            start_col: 50,
            width: 20,
            height: 2,
            position: gc_overlay::DetailPosition::SideRight,
        });
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 5, 0, 24, 120);

        let output = String::from_utf8_lossy(&buf);
        assert!(
            output.contains("\x1b[6;51H"),
            "old detail layout should be cleared when no new detail is needed: {output:?}"
        );
        handler.commit_overlay_write(handler.overlay_write_ticket());
        assert!(handler.last_detail_layout.is_none());
    }

    #[test]
    fn test_settled_selection_without_description_does_not_repaint_old_detail() {
        let old_desc = format!("{}UNIQUEDETAILMARKER", "alpha ".repeat(20));
        let mut handler = make_visible_handler(vec![
            command_suggestion("old", Some(&old_desc)),
            command_suggestion("new", None),
        ])
        .with_popup_widths(20, 40)
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        handler.overlay.selected = Some(0);

        let mut first = Vec::new();
        handler.render_at(&mut first, 5, 0, 24, 120);
        assert!(
            String::from_utf8_lossy(&first).contains("UNIQUEDETAILMARKER"),
            "setup must render the first item's detail text"
        );
        assert_eq!(handler.detail_debounce.displayed_idx, Some(0));

        handler.detail_box_debounce_ms = 80;
        handler.overlay.selected = Some(1);
        handler.detail_debounce.last_change_at =
            Some(Instant::now() - std::time::Duration::from_millis(100));
        let mut settled = Vec::new();
        handler.render_at(&mut settled, 5, 0, 24, 120);
        assert!(
            !String::from_utf8_lossy(&settled).contains("UNIQUEDETAILMARKER"),
            "settled no-description selection must not render old detail text"
        );

        let mut repaint = Vec::new();
        handler.render_at(&mut repaint, 5, 0, 24, 120);

        let output = String::from_utf8_lossy(&repaint);
        assert!(
            !output.contains("UNIQUEDETAILMARKER"),
            "later repaint must not debounce back to the previous detail text: {output:?}"
        );
        assert_eq!(handler.detail_debounce.displayed_idx, Some(1));
    }

    #[test]
    fn test_render_at_uses_runtime_popup_and_detail_size_knobs() {
        let mut min_width_handler =
            make_visible_handler(vec![command_suggestion("sh", None)]).with_popup_widths(35, 120);
        let mut min_buf = Vec::new();

        min_width_handler.render_at(&mut min_buf, 5, 0, 24, 120);
        min_width_handler.commit_overlay_write(min_width_handler.overlay_write_ticket());

        assert_eq!(
            min_width_handler
                .last_layout
                .as_ref()
                .expect("min-width render should commit a layout")
                .width,
            35
        );

        let long_text = "x".repeat(200);
        let mut max_width_handler =
            make_visible_handler(vec![command_suggestion(&long_text, None)])
                .with_popup_widths(10, 30);
        let mut max_buf = Vec::new();

        max_width_handler.render_at(&mut max_buf, 5, 0, 24, 120);
        max_width_handler.commit_overlay_write(max_width_handler.overlay_write_ticket());

        assert_eq!(
            max_width_handler
                .last_layout
                .as_ref()
                .expect("max-width render should commit a layout")
                .width,
            30
        );

        let detail_desc =
            "DETAILSIZING alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu";
        let mut detail_handler =
            make_selected_handler(command_suggestion("checkout", Some(detail_desc)))
                .with_popup_widths(20, 40)
                .with_description_box(DescriptionBoxMode::Side, 30, 2, 0);
        let mut detail_buf = Vec::new();

        detail_handler.render_at(&mut detail_buf, 5, 0, 24, 120);
        detail_handler.commit_overlay_write(detail_handler.overlay_write_ticket());

        let detail_layout = detail_handler
            .last_detail_layout
            .as_ref()
            .expect("detail sizing render should commit a detail layout");
        assert_eq!(detail_layout.width, 30);
        assert_eq!(detail_layout.height, 2);
    }

    #[test]
    fn test_render_at_skips_old_clear_when_feedback_only_render_scrolls() {
        let mut handler = make_handler();
        handler.overlay_scroll_deficit = 4;
        handler.last_layout = Some(PopupLayout {
            start_row: 19,
            start_col: 70,
            width: 10,
            height: 1,
            scroll_deficit: 4,
        });
        handler.feedback = AsyncFeedback::Loading {
            spawned_at: std::time::Instant::now(),
        };
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 23, 0, 24, 80);
        handler.commit_overlay_write(handler.overlay_write_ticket());

        let output = String::from_utf8_lossy(&buf);
        assert!(
            !output.contains("\x1b[20;71H"),
            "stale feedback-only clear at old popup coordinates must be skipped: {output:?}"
        );
        assert_eq!(
            handler
                .last_layout
                .as_ref()
                .expect("feedback layout")
                .scroll_deficit,
            handler.overlay_scroll_deficit
        );
    }

    #[test]
    fn test_render_at_bumps_output_epoch_for_proxy_stale_write_gate() {
        let mut handler = make_visible_handler(numbered_suggestions(3));
        let before_epoch = handler.output_epoch();
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 5, 0, 24, 80);

        assert!(!buf.is_empty());
        assert!(handler.output_epoch() > before_epoch);
    }

    #[test]
    fn test_render_at_commits_layout_only_after_overlay_write_ack() {
        let mut handler = make_visible_handler(numbered_suggestions(8));
        handler.overlay_scroll_deficit = 4;
        handler.last_layout = Some(PopupLayout {
            start_row: 19,
            start_col: 70,
            width: 10,
            height: 2,
            scroll_deficit: 4,
        });
        let mut buf = Vec::new();

        handler.render_at(&mut buf, 22, 0, 24, 80);

        assert!(!buf.is_empty());
        assert_eq!(
            handler.overlay_scroll_deficit, 4,
            "staged render must not commit scroll deficit before stdout write succeeds"
        );
        let layout = handler.last_layout.as_ref().expect("committed old layout");
        assert_eq!(layout.start_row, 19);
        assert_eq!(layout.start_col, 70);
        assert_eq!(layout.scroll_deficit, 4);

        handler.commit_overlay_write(handler.overlay_write_ticket());

        let layout = handler.last_layout.as_ref().expect("committed new layout");
        assert_eq!(handler.overlay_scroll_deficit, layout.scroll_deficit);
        assert_ne!(
            layout.start_col, 70,
            "acknowledged render should replace the previous committed layout"
        );
    }

    #[test]
    fn test_apply_block_result_uses_live_geometry_when_word_unchanged() {
        let mut handler = make_handler();
        handler.prime_dynamic_ctx_for_buffer("git checkout main", 17);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        {
            let mut p = parser.lock().unwrap();
            p.process_bytes(b"\x1b[11;1H");
            p.state_mut()
                .predict_command_buffer("git checkout main".to_string(), 17);
        }
        let mut buf = Vec::new();

        handler.apply_block_result(
            &parser,
            &mut buf,
            Some(DynamicResult::Loaded {
                provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Branches),
                suggestions: vec![Suggestion {
                    text: "main".into(),
                    kind: SuggestionKind::GitBranch,
                    source: SuggestionSource::Git,
                    ..Default::default()
                }],
            }),
            None,
            None,
            Vec::new(),
            0,
            0,
            24,
            80,
            (0, 0, u64::MAX),
            "main",
        );

        let output = String::from_utf8_lossy(&buf);
        assert!(
            output.contains("\x1b[12;1H"),
            "async block merge must render at live cursor row, not spawn-time row: {output:?}"
        );
    }

    #[test]
    fn test_apply_block_result_replacement_resets_detail_debounce_state() {
        let mut handler = make_handler().with_description_box(DescriptionBoxMode::Side, 60, 5, 200);
        handler.visible = true;
        handler.detail_debounce.displayed_idx = Some(1);
        handler.detail_debounce.last_change_at = Some(Instant::now());
        handler.detail_debounce.pending = true;
        handler.prime_dynamic_ctx_for_buffer("git checkout main", 17);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 120)));
        {
            let mut p = parser.lock().unwrap();
            p.process_bytes(b"\x1b[6;1H");
            p.state_mut()
                .predict_command_buffer("git checkout main".to_string(), 17);
        }
        let mut buf = Vec::new();

        handler.apply_block_result(
            &parser,
            &mut buf,
            Some(DynamicResult::Loaded {
                provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Branches),
                suggestions: vec![command_suggestion(
                    "main",
                    Some("MAINDETAIL alpha beta gamma delta epsilon zeta eta theta"),
                )],
            }),
            None,
            None,
            Vec::new(),
            0,
            0,
            24,
            120,
            (0, 0, u64::MAX),
            "main",
        );

        assert_eq!(handler.detail_debounce.displayed_idx, None);
        assert_eq!(handler.detail_debounce.last_change_at, None);
        assert!(
            !handler.detail_debounce.pending,
            "replacing the result set must not keep an old detail redraw timer armed"
        );
    }

    #[test]
    fn test_manual_trigger_clears_debounce_suppression() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        // Suppress via arrow
        handler.process_key(&KeyEvent::ArrowUp, &parser, &mut buf);
        assert!(handler.is_debounce_suppressed());
        // Clear via manual trigger (Ctrl+/)
        handler.process_key(&KeyEvent::CtrlSlash, &parser, &mut buf);
        assert!(!handler.is_debounce_suppressed());
    }

    // --- DynamicCtxSnapshot staleness truth table ---

    /// Test-only helper: build a `CommandContext` with the minimum field
    /// set the staleness tests care about. Everything else defaults to the
    /// "unquoted, first segment, not a flag" configuration.
    fn ctx(
        cmd: &str,
        args: &[&str],
        preceding_flag: Option<&str>,
        word_idx: usize,
        current_word: &str,
    ) -> gc_buffer::CommandContext {
        gc_buffer::CommandContext {
            command: Some(cmd.to_string()),
            args: args.iter().map(|s| s.to_string()).collect(),
            current_word: current_word.to_string(),
            word_index: word_idx,
            is_flag: false,
            is_long_flag: false,
            preceding_flag: preceding_flag.map(|s| s.to_string()),
            in_pipe: false,
            in_redirect: false,
            quote_state: gc_buffer::QuoteState::None,
            is_first_segment: true,
        }
    }

    #[test]
    fn dynamic_ctx_identical_context_is_not_stale() {
        let base = ctx("git", &["checkout"], None, 2, "");
        let snap = DynamicCtxSnapshot::capture(&base, false);
        assert!(
            !snap.is_stale_against(&base),
            "identical context must not be stale"
        );
    }

    #[test]
    fn dynamic_ctx_different_command_is_stale() {
        let base = ctx("git", &["checkout"], None, 2, "");
        let snap = DynamicCtxSnapshot::capture(&base, false);
        let changed = ctx("docker", &["checkout"], None, 2, "");
        assert!(
            snap.is_stale_against(&changed),
            "different command must be stale"
        );
    }

    #[test]
    fn dynamic_ctx_different_args_is_stale() {
        let base = ctx("git", &["checkout"], None, 2, "");
        let snap = DynamicCtxSnapshot::capture(&base, false);
        let changed = ctx("git", &["branch"], None, 2, "");
        assert!(
            snap.is_stale_against(&changed),
            "different args must be stale"
        );
    }

    #[test]
    fn dynamic_ctx_different_preceding_flag_is_stale() {
        let base = ctx("git", &["checkout"], None, 2, "");
        let snap = DynamicCtxSnapshot::capture(&base, false);
        let changed = ctx("git", &["checkout"], Some("-b"), 2, "");
        assert!(
            snap.is_stale_against(&changed),
            "different preceding_flag must be stale"
        );
    }

    #[test]
    fn dynamic_ctx_different_word_index_is_stale() {
        let base = ctx("git", &["checkout"], None, 2, "");
        let snap = DynamicCtxSnapshot::capture(&base, false);
        let changed = ctx("git", &["checkout"], None, 3, "");
        assert!(
            snap.is_stale_against(&changed),
            "different word_index must be stale"
        );
    }

    #[test]
    fn dynamic_ctx_spawned_word_unchanged_is_not_stale() {
        // script_template generator: spawn captured current_word,
        // current context still has the same current_word.
        let base = ctx("docker", &["inspect"], None, 2, "ar");
        let snap = DynamicCtxSnapshot::capture(&base, true);
        let same_word = ctx("docker", &["inspect"], None, 2, "ar");
        assert!(
            !snap.is_stale_against(&same_word),
            "unchanged spawned current_word must not be stale"
        );
    }

    #[test]
    fn dynamic_ctx_spawned_word_changed_is_stale() {
        // The `docker inspect ar` vs `docker inspect arg` case: script
        // template substitutes `{current_token}` literally, so each
        // invocation produces a disjoint result set.
        let base = ctx("docker", &["inspect"], None, 2, "ar");
        let snap = DynamicCtxSnapshot::capture(&base, true);
        let extended_word = ctx("docker", &["inspect"], None, 2, "arg");
        assert!(
            snap.is_stale_against(&extended_word),
            "changed spawned current_word must be stale"
        );
    }

    #[test]
    fn dynamic_ctx_no_spawned_word_prefix_extension_allowed() {
        // Non-script-template generators (git branches, fuzzy filters):
        // capture with `uses_current_word = false`, so typing more
        // characters of the prefix is not a staleness trigger.
        let base = ctx("git", &["checkout"], None, 2, "ma");
        let snap = DynamicCtxSnapshot::capture(&base, false);
        let extended = ctx("git", &["checkout"], None, 2, "main");
        assert!(
            !snap.is_stale_against(&extended),
            "prefix extension must not be stale when no generator depends on current_word"
        );
    }

    #[test]
    fn dynamic_ctx_capture_with_uses_current_word_true_captures_word() {
        let c = ctx("docker", &["inspect"], None, 2, "ar");
        let snap = DynamicCtxSnapshot::capture(&c, true);
        assert_eq!(snap.spawned_current_word, Some("ar".to_string()));
    }

    #[test]
    fn dynamic_ctx_capture_with_uses_current_word_false_no_word() {
        let c = ctx("git", &["checkout"], None, 2, "ma");
        let snap = DynamicCtxSnapshot::capture(&c, false);
        assert!(snap.spawned_current_word.is_none());
    }

    /// Helper: build a minimal generator with the given js_runtime kind +
    /// source (or no js_runtime if `kind` is None). Keeps the trio of
    /// predicate tests below readable.
    fn js_runtime_generator(
        kind: Option<gc_suggest::specs::JsRuntimeKind>,
    ) -> gc_suggest::specs::GeneratorSpec {
        js_runtime_generator_reading_tokens(kind, false)
    }

    /// Like [`js_runtime_generator`], but sets the load-time derived
    /// `post_process_reads_tokens` flag the pin decision consumes.
    fn js_runtime_generator_reading_tokens(
        kind: Option<gc_suggest::specs::JsRuntimeKind>,
        post_process_reads_tokens: bool,
    ) -> gc_suggest::specs::GeneratorSpec {
        gc_suggest::specs::GeneratorSpec {
            generator_type: None,
            script: None,
            script_template: None,
            transforms: Vec::new(),
            cache: None,
            requires_js: kind.is_some(),
            lowered_from_requires_js: false,
            static_extracted_subprocess: false,
            js_source: None,
            js_runtime: kind.map(|kind| {
                std::sync::Arc::new(gc_suggest::specs::JsRuntimeSpec {
                    kind,
                    source: "(_, _, _) => []".to_string(),
                    self_contained: true,
                    timeout_ms: None,
                    allow_shell_command: false,
                    post_process_reads_tokens,
                })
            }),
            corrected_in: None,
            template: None,
            path_filter: None,
            params: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn js_runtime_custom_pins_current_word() {
        let gen = js_runtime_generator(Some(gc_suggest::specs::JsRuntimeKind::Custom));
        assert!(
            generator_depends_on_current_word(&gen),
            "Custom JS bodies see currentToken/searchTerm/tokens — must pin current_word"
        );
    }

    #[test]
    fn js_runtime_script_function_pins_current_word() {
        let gen = js_runtime_generator(Some(gc_suggest::specs::JsRuntimeKind::ScriptFunction));
        assert!(
            generator_depends_on_current_word(&gen),
            "ScriptFunction bodies receive (tokens, ctx) — must pin current_word"
        );
    }

    #[test]
    fn js_runtime_post_process_does_not_pin_current_word() {
        // A PostProcess body that declares only `out` sees nothing but the
        // upstream script's stdout — the live current_word never reaches
        // it, so pinning it would re-introduce the prefix-extension
        // staleness bug.
        let gen = js_runtime_generator(Some(gc_suggest::specs::JsRuntimeKind::PostProcess));
        assert!(
            !generator_depends_on_current_word(&gen),
            "one-param PostProcess only sees stdout — must not pin current_word"
        );
    }

    #[test]
    fn js_runtime_post_process_reading_tokens_pins_current_word() {
        // Fig passes `tokens` — ending in the in-progress word — as the
        // second postProcess argument. A body that declares it (lsof's
        // `e[1].match(...)`, git-cliff's `c.pop()`) can produce different
        // results per keystroke, so results spawned for one word must not
        // merge into the popup for another.
        let gen = js_runtime_generator_reading_tokens(
            Some(gc_suggest::specs::JsRuntimeKind::PostProcess),
            true,
        );
        assert!(
            generator_depends_on_current_word(&gen),
            "PostProcess bodies that read tokens must pin current_word"
        );
    }

    #[test]
    fn js_runtime_token_only_pins_current_word() {
        // TokenOnly bodies receive `tokens`, `currentToken`, and
        // `previousToken` as their entire input surface (see
        // `install_token_only_globals`). Without pinning, suggestions
        // computed for `kubectl get po` would silently merge with the
        // popup when the user later types the `d` of `pods`.
        let gen = js_runtime_generator(Some(gc_suggest::specs::JsRuntimeKind::TokenOnly));
        assert!(
            generator_depends_on_current_word(&gen),
            "TokenOnly bodies branch on tokens/currentToken — must pin current_word"
        );
    }

    #[test]
    fn script_template_with_current_token_pins_current_word() {
        let gen = gc_suggest::specs::GeneratorSpec {
            generator_type: None,
            script: None,
            script_template: Some(vec!["echo".to_string(), "{current_token}".to_string()]),
            transforms: Vec::new(),
            cache: None,
            requires_js: false,
            lowered_from_requires_js: false,
            static_extracted_subprocess: false,
            js_source: None,
            js_runtime: None,
            corrected_in: None,
            template: None,
            path_filter: None,
            params: std::collections::BTreeMap::new(),
        };
        assert!(
            generator_depends_on_current_word(&gen),
            "{{current_token}} placeholder requires the live current_word"
        );
    }

    #[test]
    fn script_template_without_current_token_does_not_pin() {
        // A template that interpolates only `{prev_token}` has no live
        // current-word dependency and must NOT pin.
        let gen = gc_suggest::specs::GeneratorSpec {
            generator_type: None,
            script: None,
            script_template: Some(vec!["echo".to_string(), "{prev_token}".to_string()]),
            transforms: Vec::new(),
            cache: None,
            requires_js: false,
            lowered_from_requires_js: false,
            static_extracted_subprocess: false,
            js_source: None,
            js_runtime: None,
            corrected_in: None,
            template: None,
            path_filter: None,
            params: std::collections::BTreeMap::new(),
        };
        assert!(
            !generator_depends_on_current_word(&gen),
            "templates without {{current_token}} have no live current-word dependency"
        );
    }

    #[test]
    fn aws_sdk_fallback_generator_detection_requires_type_and_script() {
        let mut gen = gc_suggest::specs::GeneratorSpec {
            generator_type: Some(
                gc_suggest::providers::ProviderKind::AwsSdk
                    .type_str()
                    .to_string(),
            ),
            script: Some(vec![
                "aws".to_string(),
                "iam".to_string(),
                "list-roles".to_string(),
            ]),
            script_template: None,
            transforms: Vec::new(),
            cache: None,
            requires_js: false,
            lowered_from_requires_js: false,
            static_extracted_subprocess: false,
            js_source: None,
            js_runtime: None,
            corrected_in: None,
            template: None,
            path_filter: None,
            params: std::collections::BTreeMap::new(),
        };

        assert!(is_aws_sdk_fallback_generator(&gen));
        gen.script = None;
        assert!(!is_aws_sdk_fallback_generator(&gen));
        gen.script_template = Some(vec!["aws".to_string(), "iam".to_string()]);
        assert!(is_aws_sdk_fallback_generator(&gen));
        gen.generator_type = Some("git_branches".to_string());
        assert!(!is_aws_sdk_fallback_generator(&gen));
    }

    // --- dismiss/trigger dynamic_task abort verification ---

    #[tokio::test]
    async fn test_dismiss_clears_dynamic_task_and_rx() {
        // Regression: dismiss() must abort any in-flight generator task
        // AND clear dynamic_rx/dynamic_ctx so a subsequent trigger can
        // start fresh without merging stale results.
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "test".to_string(),
            ..Default::default()
        }]);

        // Populate dynamic state as if generators were in flight.
        let (_tx, rx) = mpsc::channel::<DynamicResult>(1);
        handler.dynamic_rx = Some(rx);
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(
            &ctx("git", &["checkout"], None, 2, ""),
            false,
        ));
        handler.dynamic_task = Some(tokio::spawn(async {
            // Long-running task that must be aborted.
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }));

        let mut stdout_buf = Vec::new();
        handler.dismiss(&mut stdout_buf);

        assert!(
            handler.dynamic_task.is_none(),
            "dismiss must clear dynamic_task"
        );
        assert!(
            handler.dynamic_rx.is_none(),
            "dismiss must clear dynamic_rx"
        );
        assert!(
            handler.dynamic_ctx.is_none(),
            "dismiss must clear dynamic_ctx"
        );
    }

    #[tokio::test]
    async fn test_trigger_aborts_in_flight_generators() {
        // Regression: when trigger() fires with a new context, any
        // in-flight generator task from a previous trigger must be
        // aborted and dynamic_rx/dynamic_ctx cleared before the new
        // generators are spawned. Otherwise stale generator results
        // could be merged into an unrelated completion site.
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));

        // Set buffer state so trigger() doesn't early-return on empty.
        {
            let mut p = parser.lock().unwrap();
            p.state_mut().predict_command_buffer("git ".to_string(), 4);
        }

        // Populate in-flight dynamic state mimicking a prior trigger that
        // spawned generators against a different command.
        let (_tx, rx) = mpsc::channel::<DynamicResult>(1);
        handler.dynamic_rx = Some(rx);
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(
            &ctx("old-cmd", &[], None, 0, ""),
            false,
        ));
        handler.dynamic_task = Some(tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }));

        let mut stdout = Vec::new();
        handler.trigger(&parser, &mut stdout);

        // trigger() may re-populate dynamic_rx/ctx/task if the new buffer
        // produced new async generators. What matters is that the OLD
        // values were replaced, not their specific new state.
        if let Some(ref snapshot) = handler.dynamic_ctx {
            assert_ne!(
                snapshot.command.as_deref(),
                Some("old-cmd"),
                "trigger() must clear or replace stale dynamic_ctx"
            );
        }
    }

    #[tokio::test]
    async fn test_trigger_static_with_async_reserves_indicator_row_in_cached_layout() {
        let specs_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs");
        if !specs_dir.exists() {
            return;
        }
        let engine = SuggestionEngine::new(&[specs_dir]).unwrap();
        let mut handler = make_handler();
        handler.engine = Arc::new(engine);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        {
            let mut p = parser.lock().unwrap();
            p.state_mut()
                .predict_command_buffer("git checkout ".to_string(), 13);
        }

        let mut stdout = Vec::new();
        handler.trigger(&parser, &mut stdout);
        handler.commit_overlay_write(handler.overlay_write_ticket());

        let layout = handler
            .last_layout
            .clone()
            .expect("trigger must paint a layout when static suggestions are present");
        assert!(
            handler.feedback.is_loading(),
            "spawn_generators must run before render_at so feedback=Loading at paint time"
        );
        let visible_count = handler.suggestions.len().min(handler.max_visible) as u16;
        assert!(
            visible_count >= 1,
            "git checkout must yield static suggestions"
        );
        assert_eq!(
            layout.height,
            visible_count + 1,
            "cached layout must reserve the indicator row (visible={visible_count}, height={})",
            layout.height,
        );
    }

    #[tokio::test]
    async fn test_abort_dynamic_task_and_clear_ctx_clears_both_fields() {
        let mut handler = make_handler();
        handler.dynamic_task = Some(tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }));
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(
            &ctx("git", &["checkout"], None, 2, ""),
            false,
        ));

        handler.abort_dynamic_task_and_clear_ctx();

        assert!(handler.dynamic_task.is_none());
        assert!(handler.dynamic_ctx.is_none());
    }

    #[test]
    fn build_env_snapshot_empty_when_no_providers() {
        // When no provider is scheduled this pass, the caller pays
        // zero cost for an env walk we don't need — pins the hot-path
        // optimization. A future refactor that collapsed the branch to
        // `std::env::vars().collect()` would flip this to non-empty on
        // every CI host (PATH is always set).
        let snapshot = build_env_snapshot(false, None);
        assert!(
            snapshot.is_empty(),
            "expected empty map when has_providers=false, got {} entries",
            snapshot.len()
        );
    }

    #[test]
    fn build_env_snapshot_populated_when_providers_present() {
        // When at least one provider is scheduled, the snapshot must
        // carry the real process env. PATH is the sentinel key — it is
        // set on every CI host we target (macOS and Linux runners
        // both) and is part of the default shell environment. A future
        // refactor that collapsed the branch to always-empty would
        // break every provider that reads `ctx.env`.
        let snapshot = build_env_snapshot(true, None);
        assert!(
            snapshot.contains_key("PATH"),
            "expected PATH in env snapshot when has_providers=true; \
             snapshot had {} entries",
            snapshot.len()
        );
    }

    #[test]
    fn build_env_snapshot_prefers_shell_reported_env() {
        let shell_env = std::collections::HashMap::from([(
            "AWS_PROFILE".to_string(),
            "session-profile".to_string(),
        )]);

        let snapshot = build_env_snapshot(true, Some(&shell_env));

        assert_eq!(
            snapshot.get("AWS_PROFILE").map(String::as_str),
            Some("session-profile")
        );
        assert_eq!(
            snapshot.get("PATH"),
            None,
            "shell-reported env should be used as the authoritative snapshot"
        );
    }

    fn dedup_suggestion(text: &str) -> Suggestion {
        Suggestion {
            text: text.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn changed_files_take_the_place_of_plain_rows() {
        let row = |text: &str, source| Suggestion {
            text: text.into(),
            source,
            ..Default::default()
        };
        let changed = |text: &str| {
            let mut s = row(text, gc_suggest::SuggestionSource::Git);
            s.set_file_status(Some(gc_suggest::FileStatus::Modified));
            s
        };
        use gc_suggest::SuggestionSource as S;
        let mut existing = vec![row("a", S::Filesystem), row("b", S::Filesystem)];
        let incoming = vec![
            row("c", S::Script),
            changed("a"),
            changed("c"),
            changed("d"),
        ];
        let left = adopt_changed_files(&mut existing, incoming);
        let texts: Vec<_> = left.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["c", "d"]);
        assert!(left.iter().all(|s| s.file_status.is_some()));
        assert!(existing[0].file_status.is_some());
        assert!(existing[1].file_status.is_none());
    }

    #[test]
    fn merge_dedup_against_drops_text_duplicates_from_existing_pool() {
        let existing = vec![dedup_suggestion("main")];
        let incoming = vec![dedup_suggestion("main"), dedup_suggestion("dev")];
        let kept = merge_dedup_against(&existing, incoming);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].text, "dev");
    }

    #[test]
    fn merge_dedup_against_drops_duplicates_within_same_batch() {
        let incoming = vec![
            dedup_suggestion("main"),
            dedup_suggestion("main"),
            dedup_suggestion("dev"),
        ];
        let kept = merge_dedup_against(&[], incoming);
        let texts: Vec<&str> = kept.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, vec!["main", "dev"]);
    }

    // --- clear_expired_feedback state machine ---

    #[test]
    fn test_clear_expired_feedback_returns_false_when_idle() {
        let mut handler = make_visible_handler(Vec::new()).with_feedback_dismiss_ms(1200);
        handler.feedback = AsyncFeedback::Idle;
        let mut buf: Vec<u8> = Vec::new();
        assert!(!handler.clear_expired_feedback(&mut buf));
        assert!(buf.is_empty());
    }

    #[test]
    fn test_clear_expired_feedback_returns_false_when_loading() {
        let mut handler = make_visible_handler(Vec::new()).with_feedback_dismiss_ms(1200);
        handler.feedback = AsyncFeedback::Loading {
            spawned_at: std::time::Instant::now(),
        };
        let mut buf: Vec<u8> = Vec::new();
        assert!(!handler.clear_expired_feedback(&mut buf));
        assert!(buf.is_empty());
    }

    #[test]
    fn test_clear_expired_feedback_returns_false_when_dismiss_disabled() {
        let mut handler = make_visible_handler(Vec::new()).with_feedback_dismiss_ms(0);
        handler.feedback = AsyncFeedback::Empty {
            since: std::time::Instant::now() - std::time::Duration::from_secs(10),
        };
        let mut buf: Vec<u8> = Vec::new();
        assert!(!handler.clear_expired_feedback(&mut buf));
        assert!(buf.is_empty());
    }

    #[test]
    fn test_clear_expired_feedback_returns_false_when_not_yet_expired() {
        let mut handler = make_visible_handler(Vec::new()).with_feedback_dismiss_ms(10_000);
        handler.feedback = AsyncFeedback::Empty {
            since: std::time::Instant::now(),
        };
        let mut buf: Vec<u8> = Vec::new();
        assert!(!handler.clear_expired_feedback(&mut buf));
        assert!(handler.visible);
        assert!(buf.is_empty());
    }

    #[test]
    fn test_clear_expired_feedback_dismisses_on_expired_empty() {
        let mut handler = make_visible_handler(Vec::new()).with_feedback_dismiss_ms(1200);
        handler.feedback = AsyncFeedback::Empty {
            since: std::time::Instant::now() - std::time::Duration::from_millis(2000),
        };
        let mut buf: Vec<u8> = Vec::new();
        assert!(handler.clear_expired_feedback(&mut buf));
        assert!(!handler.visible);
        assert!(matches!(handler.feedback, AsyncFeedback::Idle));
    }

    #[test]
    fn test_clear_expired_feedback_partial_error_with_suggestions_demotes_to_idle() {
        // Regression: PartialError expiry with merged suggestions must keep popup visible.
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "main".into(),
            kind: SuggestionKind::GitBranch,
            ..Default::default()
        }])
        .with_feedback_dismiss_ms(1200);
        handler.feedback = AsyncFeedback::PartialError {
            failed: vec!["git script".into()],
            since: std::time::Instant::now() - std::time::Duration::from_millis(2000),
        };
        let mut buf: Vec<u8> = Vec::new();
        assert!(handler.clear_expired_feedback(&mut buf));
        assert!(handler.visible, "popup must stay visible");
        assert_eq!(handler.suggestions.len(), 1, "suggestions must survive");
        assert!(matches!(handler.feedback, AsyncFeedback::Idle));
    }

    #[test]
    fn test_clear_expired_feedback_bordered_partial_error_paints_displaced_border_row() {
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "main".into(),
            kind: SuggestionKind::GitBranch,
            ..Default::default()
        }])
        .with_feedback_dismiss_ms(1200);
        handler.theme = PopupTheme {
            borders: true,
            ..PopupTheme::default()
        };
        handler.last_layout = Some(PopupLayout {
            start_row: 5,
            start_col: 10,
            width: 20,
            height: 4,
            scroll_deficit: 0,
        });
        handler.feedback = AsyncFeedback::PartialError {
            failed: vec!["git script".into()],
            since: std::time::Instant::now() - std::time::Duration::from_millis(2000),
        };

        let mut buf: Vec<u8> = Vec::new();
        assert!(handler.clear_expired_feedback(&mut buf));
        assert!(matches!(handler.feedback, AsyncFeedback::Idle));

        let painted = String::from_utf8_lossy(&buf).into_owned();
        assert!(
            painted.contains("\x1b[8;11H"),
            "indicator row must be addressed: {painted:?}"
        );
        assert!(
            painted.contains("\x1b[9;11H"),
            "displaced bottom-border row must be cleared: {painted:?}"
        );
        // A new bottom border must be drawn at the shrunk-bottom position.
        assert!(
            painted.contains('╰') && painted.contains('╯'),
            "bottom border must be redrawn at the new position: {painted:?}"
        );

        let shrunk = handler.last_layout.clone().expect("layout retained");
        assert_eq!(shrunk.height, 3);
        let mut clear_buf: Vec<u8> = Vec::new();
        clear_popup(&mut clear_buf, &shrunk, &handler.terminal_profile);
        let clear_text = String::from_utf8_lossy(&clear_buf).into_owned();
        // Rows 5,6,7 must be addressed by clear_popup (1-based 6,7,8).
        for row_1based in [6_u16, 7, 8] {
            let needle = format!("\x1b[{row_1based};11H");
            assert!(
                clear_text.contains(&needle),
                "clear_popup must address row {row_1based}: {clear_text:?}"
            );
        }
    }

    #[test]
    fn test_pending_failed_accumulates_across_two_try_merge_dynamic_calls() {
        // Cross-batch accumulation: an Error in batch 1 must survive into
        // the disconnect-time terminal feedback computed in batch 2.
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "--flag".into(),
            kind: SuggestionKind::Flag,
            source: SuggestionSource::Spec,
            ..Default::default()
        }]);
        let base_ctx = gc_buffer::parse_command_context("", 0);
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(&base_ctx, false));
        handler.feedback = AsyncFeedback::Loading {
            spawned_at: std::time::Instant::now(),
        };

        let (tx, rx) = mpsc::channel::<DynamicResult>(2);
        // Batch 1: send Error only, do NOT drop tx — channel is still open.
        tx.try_send(DynamicResult::Error {
            provider: ProviderTag::Script("npm".into()),
            message: "oops".into(),
        })
        .unwrap();
        handler.dynamic_rx = Some(rx);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.try_merge_dynamic(&parser, &mut buf);

        // After batch 1: pending_failed has the npm error, feedback still Loading.
        assert_eq!(handler.pending_failed.len(), 1);
        assert!(handler.feedback.is_loading());

        // Batch 2: send Loaded then drop tx so the channel disconnects.
        tx.try_send(DynamicResult::Loaded {
            provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Branches),
            suggestions: vec![Suggestion {
                text: "main".into(),
                kind: SuggestionKind::GitBranch,
                source: SuggestionSource::Git,
                ..Default::default()
            }],
        })
        .unwrap();
        drop(tx);
        handler.try_merge_dynamic(&parser, &mut buf);

        // After batch 2 + disconnect: PartialError with the npm error from
        // batch 1 must have survived.
        match handler.feedback_kind() {
            AsyncFeedback::PartialError { failed, .. } => {
                assert_eq!(failed.len(), 1, "batch-1 error must survive batch-2");
            }
            other => panic!("expected PartialError feedback, got {other:?}"),
        }
    }

    #[test]
    fn test_pending_empty_count_accumulates_across_two_try_merge_dynamic_calls() {
        // Symmetric variant of the cross-batch accumulation test, for empty.
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "--flag".into(),
            kind: SuggestionKind::Flag,
            source: SuggestionSource::Spec,
            ..Default::default()
        }]);
        let base_ctx = gc_buffer::parse_command_context("", 0);
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(&base_ctx, false));
        handler.feedback = AsyncFeedback::Loading {
            spawned_at: std::time::Instant::now(),
        };

        let (tx, rx) = mpsc::channel::<DynamicResult>(2);
        // Batch 1: Empty only, channel still open.
        tx.try_send(DynamicResult::Empty {
            provider: ProviderTag::Script("npm".into()),
        })
        .unwrap();
        handler.dynamic_rx = Some(rx);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.try_merge_dynamic(&parser, &mut buf);

        assert_eq!(handler.pending_empty_count, 1);
        assert!(handler.feedback.is_loading());

        // Batch 2: Loaded then drop tx.
        tx.try_send(DynamicResult::Loaded {
            provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Branches),
            suggestions: vec![Suggestion {
                text: "main".into(),
                kind: SuggestionKind::GitBranch,
                source: SuggestionSource::Git,
                ..Default::default()
            }],
        })
        .unwrap();
        drop(tx);
        handler.try_merge_dynamic(&parser, &mut buf);

        assert_eq!(handler.pending_empty_count, 0, "drained on disconnect");
        assert_eq!(handler.pending_failed.len(), 0, "no errors accumulated");
    }

    // --- try_merge_dynamic disconnect branches ---

    #[test]
    fn test_try_merge_dynamic_error_only_disconnect_yields_error() {
        let mut handler = make_visible_handler(Vec::new());
        let base_ctx = gc_buffer::parse_command_context("", 0);
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(&base_ctx, false));

        let (tx, rx) = mpsc::channel::<DynamicResult>(1);
        tx.try_send(DynamicResult::Error {
            provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Branches),
            message: "boom".into(),
        })
        .unwrap();
        drop(tx);
        handler.dynamic_rx = Some(rx);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.try_merge_dynamic(&parser, &mut buf);

        match handler.feedback_kind() {
            AsyncFeedback::Error { failed, .. } => {
                assert_eq!(failed.len(), 1, "single failed provider expected");
            }
            other => panic!("expected Error feedback, got {other:?}"),
        }
    }

    #[test]
    fn test_try_merge_dynamic_partial_error_with_static_present() {
        // Pre-seed a static suggestion, then deliver one Loaded + one Error
        // with a final disconnect. PartialError must result.
        let mut handler = make_visible_handler(vec![Suggestion {
            text: "--flag".into(),
            kind: SuggestionKind::Flag,
            source: SuggestionSource::Spec,
            ..Default::default()
        }]);
        let base_ctx = gc_buffer::parse_command_context("", 0);
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(&base_ctx, false));

        let (tx, rx) = mpsc::channel::<DynamicResult>(2);
        tx.try_send(DynamicResult::Loaded {
            provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Branches),
            suggestions: vec![Suggestion {
                text: "main".into(),
                kind: SuggestionKind::GitBranch,
                source: SuggestionSource::Git,
                ..Default::default()
            }],
        })
        .unwrap();
        tx.try_send(DynamicResult::Error {
            provider: ProviderTag::Script("npm".into()),
            message: "oops".into(),
        })
        .unwrap();
        drop(tx);
        handler.dynamic_rx = Some(rx);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.try_merge_dynamic(&parser, &mut buf);

        match handler.feedback_kind() {
            AsyncFeedback::PartialError { failed, .. } => {
                assert_eq!(failed.len(), 1);
            }
            other => panic!("expected PartialError feedback, got {other:?}"),
        }
    }

    #[test]
    fn test_try_merge_dynamic_empty_only_with_no_static_yields_empty() {
        let mut handler = make_visible_handler(Vec::new());
        let base_ctx = gc_buffer::parse_command_context("", 0);
        handler.dynamic_ctx = Some(DynamicCtxSnapshot::capture(&base_ctx, false));

        let (tx, rx) = mpsc::channel::<DynamicResult>(1);
        tx.try_send(DynamicResult::Empty {
            provider: ProviderTag::Git(gc_suggest::git::GitQueryKind::Branches),
        })
        .unwrap();
        drop(tx);
        handler.dynamic_rx = Some(rx);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.try_merge_dynamic(&parser, &mut buf);

        assert!(matches!(
            handler.feedback_kind(),
            AsyncFeedback::Empty { .. }
        ));
    }

    // --- current_feedback_kind redaction and Error → PartialError fallthrough ---

    #[test]
    fn test_current_feedback_kind_redacts_provider_when_disabled() {
        let mut handler = make_handler();
        handler.theme.show_provider_errors = false;
        handler.feedback = AsyncFeedback::Error {
            failed: vec!["git script".into()],
            since: std::time::Instant::now(),
        };
        match handler.current_feedback_kind() {
            gc_overlay::FeedbackKind::Error { provider } => {
                assert_eq!(provider, "", "provider must be redacted");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn test_current_feedback_kind_surfaces_provider_when_enabled() {
        let mut handler = make_handler();
        handler.theme.show_provider_errors = true;
        handler.feedback = AsyncFeedback::Error {
            failed: vec!["git script".into()],
            since: std::time::Instant::now(),
        };
        match handler.current_feedback_kind() {
            gc_overlay::FeedbackKind::Error { provider } => {
                assert_eq!(provider, "git script");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn test_current_feedback_kind_multi_failed_falls_through_to_partial_error() {
        let mut handler = make_handler();
        handler.feedback = AsyncFeedback::Error {
            failed: vec!["a".into(), "b".into(), "c".into()],
            since: std::time::Instant::now(),
        };
        match handler.current_feedback_kind() {
            gc_overlay::FeedbackKind::PartialError { providers } => {
                assert_eq!(providers, 3);
            }
            other => panic!("expected PartialError, got {other:?}"),
        }
    }

    #[test]
    fn test_current_feedback_kind_partial_error_clamps_at_u8_max() {
        let mut handler = make_handler();
        handler.feedback = AsyncFeedback::PartialError {
            failed: (0..300).map(|i| format!("p{i}")).collect(),
            since: std::time::Instant::now(),
        };
        match handler.current_feedback_kind() {
            gc_overlay::FeedbackKind::PartialError { providers } => {
                assert_eq!(providers, u8::MAX);
            }
            other => panic!("expected PartialError, got {other:?}"),
        }
    }

    fn detail_layout_at(start_row: u16, start_col: u16, width: u16, height: u16) -> DetailLayout {
        DetailLayout {
            start_row,
            start_col,
            width,
            height,
            position: gc_overlay::DetailPosition::SideRight,
        }
    }

    fn count_cursor_moves(buf: &[u8]) -> usize {
        let mut count = 0;
        let mut i = 0;
        while i + 1 < buf.len() {
            if buf[i] == 0x1b && buf[i + 1] == b'[' {
                let mut j = i + 2;
                while j < buf.len() && buf[j] != b'H' && buf[j] != b'l' && buf[j] != b'h' {
                    j += 1;
                }
                if j < buf.len() && buf[j] == b'H' {
                    count += 1;
                }
                i = j + 1;
            } else {
                i += 1;
            }
        }
        count
    }

    #[test]
    fn test_clear_detail_box_uncovered_by_no_covers_clears_full_rect() {
        let layout = detail_layout_at(5, 10, 4, 3);
        let mut buf = Vec::new();
        clear_detail_box_uncovered_by(&mut buf, &layout, &[]);

        assert!(buf.starts_with(b"\x1b7"), "must save cursor at start");
        assert!(buf.ends_with(b"\x1b8"), "must restore cursor at end");

        let space_count = buf.iter().filter(|&&b| b == b' ').count();
        assert_eq!(
            space_count,
            (layout.width as usize) * (layout.height as usize),
            "no covers should fully wipe the rect with width*height spaces",
        );
    }

    #[test]
    fn test_clear_detail_box_uncovered_by_full_cover_emits_no_spaces() {
        let layout = detail_layout_at(5, 10, 4, 3);
        let cover = OverlayRect {
            start_row: 4,
            start_col: 8,
            width: 12,
            height: 5,
        };
        let mut buf = Vec::new();
        clear_detail_box_uncovered_by(&mut buf, &layout, &[cover]);

        assert!(buf.starts_with(b"\x1b7"));
        assert!(buf.ends_with(b"\x1b8"));
        let space_count = buf.iter().filter(|&&b| b == b' ').count();
        assert_eq!(
            space_count, 0,
            "cover that fully contains the layout should leave no spans to clear",
        );
    }

    #[test]
    fn test_clear_detail_box_uncovered_by_split_into_left_right_slivers() {
        let layout = detail_layout_at(5, 10, 10, 2);
        let cover = OverlayRect {
            start_row: 5,
            start_col: 13,
            width: 4,
            height: 2,
        };
        let mut buf = Vec::new();
        clear_detail_box_uncovered_by(&mut buf, &layout, &[cover]);

        assert!(buf.starts_with(b"\x1b7"));
        assert!(buf.ends_with(b"\x1b8"));
        let cursor_moves = count_cursor_moves(&buf);
        assert_eq!(
            cursor_moves, 4,
            "splitting each row into two slivers should emit 2 moves * 2 rows = 4 moves",
        );
        let space_count = buf.iter().filter(|&&b| b == b' ').count();
        let expected_per_row = (layout.width - cover.width) as usize;
        assert_eq!(
            space_count,
            expected_per_row * layout.height as usize,
            "surviving widths per row must sum to (layout.width - cover.width)",
        );
    }

    #[test]
    fn test_clear_detail_box_uncovered_by_multiple_covers_disjoint() {
        let layout = detail_layout_at(5, 10, 14, 1);
        let cover_a = OverlayRect {
            start_row: 5,
            start_col: 13,
            width: 3,
            height: 1,
        };
        let cover_b = OverlayRect {
            start_row: 5,
            start_col: 19,
            width: 2,
            height: 1,
        };
        let mut buf = Vec::new();
        clear_detail_box_uncovered_by(&mut buf, &layout, &[cover_a, cover_b]);

        assert!(buf.starts_with(b"\x1b7"));
        assert!(buf.ends_with(b"\x1b8"));
        let cursor_moves = count_cursor_moves(&buf);
        assert_eq!(
            cursor_moves, 3,
            "two disjoint covers on one row should leave three slivers (3 moves)",
        );
    }

    /// Guards the zero-size early-return at the top of
    /// `clear_detail_box_uncovered_by`. A regression that flips the `||` to
    /// `&&` would let a zero-width layout slip through to the row loop and
    /// emit a save/restore-cursor pair (\x1b7\x1b8) for nothing — a low-grade
    /// scrollback corruption risk.
    #[test]
    fn test_clear_detail_box_uncovered_by_zero_width_layout_emits_nothing() {
        let layout = DetailLayout {
            start_row: 5,
            start_col: 10,
            width: 0,
            height: 3,
            position: gc_overlay::DetailPosition::SideRight,
        };
        let mut buf = Vec::new();
        clear_detail_box_uncovered_by(&mut buf, &layout, &[]);
        assert!(
            buf.is_empty(),
            "zero-width layout must short-circuit before emitting save/restore cursor: {buf:?}"
        );
    }

    /// Sibling guard for the zero-height arm of the same early-return.
    #[test]
    fn test_clear_detail_box_uncovered_by_zero_height_layout_emits_nothing() {
        let layout = DetailLayout {
            start_row: 5,
            start_col: 10,
            width: 4,
            height: 0,
            position: gc_overlay::DetailPosition::SideRight,
        };
        let mut buf = Vec::new();
        clear_detail_box_uncovered_by(&mut buf, &layout, &[]);
        assert!(
            buf.is_empty(),
            "zero-height layout must short-circuit before emitting save/restore cursor: {buf:?}"
        );
    }

    #[test]
    fn test_detail_layout_after_scroll_zero_size_returns_none() {
        let layout = DetailLayout {
            start_row: 5,
            start_col: 10,
            width: 0,
            height: 0,
            position: gc_overlay::DetailPosition::SideRight,
        };
        assert!(detail_layout_after_scroll(&layout, 1).is_none());
    }

    #[test]
    fn test_detail_layout_after_scroll_zero_scroll_clones() {
        let layout = detail_layout_at(5, 10, 12, 4);
        let result = detail_layout_after_scroll(&layout, 0).expect("zero scroll must clone");
        assert_eq!(result.start_row, layout.start_row);
        assert_eq!(result.start_col, layout.start_col);
        assert_eq!(result.width, layout.width);
        assert_eq!(result.height, layout.height);
    }

    #[test]
    fn test_detail_layout_after_scroll_fully_consumed_returns_none() {
        let layout = detail_layout_at(5, 10, 12, 3);
        assert!(
            detail_layout_after_scroll(&layout, 10).is_none(),
            "scroll that meets or exceeds end_row must drop the layout",
        );
    }

    #[test]
    fn test_detail_layout_after_scroll_partial_clip_adjusts_height() {
        let layout = detail_layout_at(2, 10, 12, 5);
        let result = detail_layout_after_scroll(&layout, 4).expect("partial clip must keep layout");
        assert_eq!(result.start_row, 0);
        assert_eq!(result.height, 3);
    }

    /// Boundary: layout starts at row 0, so `clipped_rows = scroll - 0 = scroll`
    /// directly, with no `saturating_sub` underflow involved. Guards the
    /// branch where the layout is anchored at the top of the screen and a
    /// partial scroll trims it from above.
    #[test]
    fn test_detail_layout_after_scroll_layout_at_origin_clips_full_scroll() {
        let layout = detail_layout_at(0, 0, 10, 5);
        let result = detail_layout_after_scroll(&layout, 2)
            .expect("partial clip at origin must keep layout");
        assert_eq!(result.start_row, 0);
        assert_eq!(result.height, 3);
    }

    #[test]
    fn test_detail_layout_after_scroll_scroll_below_start_row_no_clip() {
        let layout = detail_layout_at(5, 10, 12, 3);
        let result =
            detail_layout_after_scroll(&layout, 2).expect("scroll above start must keep layout");
        assert_eq!(result.start_row, 3);
        assert_eq!(result.height, 3);
    }

    #[test]
    fn test_render_for_detail_redraw_noop_when_invisible() {
        let mut handler = make_handler().with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.render_for_detail_redraw(&parser, &mut buf);
        assert!(buf.is_empty(), "no-op when handler is not visible");
    }

    #[test]
    fn test_render_for_detail_redraw_noop_when_mode_off() {
        let mut handler = make_visible_handler(vec![command_suggestion(
            "alpha",
            Some("ALPHADESC alpha beta gamma delta epsilon"),
        )]);
        handler.overlay.selected = Some(0);
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.render_for_detail_redraw(&parser, &mut buf);
        assert!(buf.is_empty(), "no-op when description_box mode is Off");
    }

    #[test]
    fn test_render_for_detail_redraw_noop_when_selection_unchanged() {
        let mut handler = make_visible_handler(vec![command_suggestion(
            "alpha",
            Some("ALPHADESC alpha beta gamma delta epsilon"),
        )])
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        handler.overlay.selected = Some(0);
        handler.detail_debounce.displayed_idx = Some(0);

        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let mut buf = Vec::new();
        handler.render_for_detail_redraw(&parser, &mut buf);
        assert!(
            buf.is_empty(),
            "no-op when displayed idx already matches selected"
        );
    }

    #[test]
    fn test_update_config_disable_auto_trigger_clears_orphaned_detail_layout() {
        let mut handler = make_visible_handler(vec![command_suggestion(
            "alpha",
            Some("ALPHADESC alpha beta gamma delta epsilon zeta eta"),
        )])
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        handler.overlay.selected = Some(0);
        handler.last_detail_layout = Some(DetailLayout {
            start_row: 7,
            start_col: 30,
            width: 25,
            height: 4,
            position: gc_overlay::DetailPosition::SideRight,
        });
        handler.last_layout = None;

        let cleanup = handler.update_config(
            PopupTheme::default(),
            Keybindings::default(),
            &[' ', '/', '-', '.'],
            10,
            1200,
            false,
            DEFAULT_MIN_POPUP_WIDTH,
            DEFAULT_MAX_POPUP_WIDTH,
            DescriptionBoxMode::Side,
            60,
            5,
            80,
            80,
            false,
        );

        let output = String::from_utf8_lossy(&cleanup);
        assert!(
            output.contains("\x1b[8;31H"),
            "cleanup must move to detail layout's start_row+1, start_col+1: {output:?}",
        );
        let space_count = cleanup.iter().filter(|&&b| b == b' ').count();
        assert!(
            space_count >= 25,
            "cleanup must include at least width spaces per detail row: got {space_count}",
        );

        let ticket = handler.overlay_write_ticket();
        assert!(
            ticket.cleanup_token.is_some(),
            "orphaned detail cleanup must be staged through the overlay write token",
        );
        handler.commit_overlay_write(ticket);
        assert!(
            handler.last_detail_layout.is_none(),
            "detail layout must be released after the cleanup write is acknowledged",
        );
    }

    // ------------------------------------------------------------------
    // Task 4: one DECSET 2026 frame per overlay update
    // ------------------------------------------------------------------

    /// Returns the byte position of a known detail-box content marker within
    /// `buf`, or panics with a message if not found.
    fn find_detail_marker(buf: &[u8], marker: &[u8]) -> usize {
        buf.windows(marker.len())
            .position(|w| w == marker)
            .unwrap_or_else(|| {
                panic!(
                    "detail marker {:?} not found in buf (len={})",
                    String::from_utf8_lossy(marker),
                    buf.len()
                )
            })
    }

    #[test]
    fn render_at_emits_exactly_one_sync_frame_on_synchronized_profile() {
        // Ghostty → Synchronized → DECSET 2026 frames expected.
        // Long description so the detail box is actually rendered.
        let description =
            "DETAIL_MARKER alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu";
        let mut handler = make_selected_handler(command_suggestion("checkout", Some(description)))
            .with_popup_widths(20, 40)
            .with_description_box(DescriptionBoxMode::Side, 60, 5, 0);
        // make_handler() already uses for_ghostty() (Synchronized), but be explicit.
        handler.terminal_profile = TerminalProfile::for_ghostty();
        let mut stdout = Vec::<u8>::new();

        handler.render_at(&mut stdout, 10, 0, 24, 120);

        let begin_count = stdout.windows(8).filter(|w| *w == b"\x1b[?2026h").count();
        let end_count = stdout.windows(8).filter(|w| *w == b"\x1b[?2026l").count();
        assert_eq!(
            begin_count, 1,
            "expected exactly one begin_sync; got {begin_count}"
        );
        assert_eq!(
            end_count, 1,
            "expected exactly one end_sync; got {end_count}"
        );

        // The detail-box bytes must be INSIDE the sync window.
        let begin_pos = stdout.windows(8).position(|w| w == b"\x1b[?2026h").unwrap();
        let end_pos = stdout.windows(8).position(|w| w == b"\x1b[?2026l").unwrap();
        let detail_pos = find_detail_marker(&stdout, b"DETAIL_MARKER");
        assert!(
            detail_pos > begin_pos && detail_pos < end_pos,
            "detail bytes must be inside the sync window \
             (begin={begin_pos}, detail={detail_pos}, end={end_pos})"
        );
    }

    #[test]
    fn render_at_pre_render_buffer_emits_no_sync_markers() {
        // iTerm2 → PreRenderBuffer → no DECSET 2026 markers.
        let mut handler = make_visible_handler(numbered_suggestions(5));
        handler.terminal_profile = TerminalProfile::for_iterm2();
        let mut stdout = Vec::<u8>::new();

        handler.render_at(&mut stdout, 10, 0, 24, 80);

        assert!(
            !stdout.windows(8).any(|w| w == b"\x1b[?2026h"),
            "PreRenderBuffer profile must not emit begin_sync"
        );
        assert!(
            !stdout.windows(8).any(|w| w == b"\x1b[?2026l"),
            "PreRenderBuffer profile must not emit end_sync"
        );
    }

    #[test]
    fn render_at_noop_renders_emit_no_bytes() {
        // Empty suggestions + no feedback → no-op render → zero bytes.
        let mut handler = make_handler();
        // make_handler() uses Ghostty (Synchronized) — sync markers would appear if not no-op.
        let mut stdout = Vec::<u8>::new();

        handler.render_at(&mut stdout, 10, 0, 24, 80);

        assert!(
            stdout.is_empty(),
            "no-op render must emit zero bytes; got {} bytes",
            stdout.len()
        );
    }

    #[test]
    fn render_at_emits_one_sync_frame_when_only_clear_runs() {
        // Boundary case: last_layout=Some(non-zero) AND suggestions=vec![] —
        // the popup was visible last frame but the user has typed a query that
        // filtered out all matches. clear_popup_unframed writes bytes (DECSC
        // \x1b7 + spaces) but render_popup_unframed early-exits because
        // suggestions.is_empty() and feedback is None. The frame helper must
        // still emit exactly one balanced begin_sync/end_sync pair around the
        // clear bytes — a future re-order of the clear/render calls could
        // regress this and only fail in live use.
        let mut handler = make_handler();
        handler.terminal_profile = TerminalProfile::for_ghostty();
        handler.last_layout = Some(PopupLayout {
            start_row: 5,
            start_col: 0,
            width: 20,
            height: 1,
            scroll_deficit: 0,
        });
        // suggestions stays empty (default); feedback stays Idle (None).
        let mut stdout = Vec::<u8>::new();

        handler.render_at(&mut stdout, 10, 0, 24, 80);

        let begin_count = stdout.windows(8).filter(|w| *w == b"\x1b[?2026h").count();
        let end_count = stdout.windows(8).filter(|w| *w == b"\x1b[?2026l").count();
        assert_eq!(
            begin_count, 1,
            "expected exactly one begin_sync; got {begin_count}"
        );
        assert_eq!(
            end_count, 1,
            "expected exactly one end_sync; got {end_count}"
        );

        // The clear bytes (DECSC \x1b7 emitted by clear_popup_unframed) must
        // sit inside the sync window.
        let begin_pos = stdout.windows(8).position(|w| w == b"\x1b[?2026h").unwrap();
        let end_pos = stdout.windows(8).position(|w| w == b"\x1b[?2026l").unwrap();
        let decsc_pos = stdout
            .windows(2)
            .position(|w| w == b"\x1b7")
            .expect("clear_popup_unframed must emit DECSC \\x1b7");
        assert!(
            decsc_pos > begin_pos && decsc_pos < end_pos,
            "clear bytes must be inside the sync window \
             (begin={begin_pos}, decsc={decsc_pos}, end={end_pos})"
        );
    }

    // Phase N follow-up stub — the production teardown_popup path is
    // intentionally not wrapped in with_overlay_update_frame yet (see PR #138
    // "Out of scope" section). When the follow-up phase routes teardown_popup
    // through the frame helper, remove this `#[ignore]` and tighten the body
    // to match render_at_emits_exactly_one_sync_frame_on_synchronized_profile.
    #[test]
    #[ignore = "Phase N follow-up: teardown_popup not yet wrapped in with_overlay_update_frame"]
    fn teardown_popup_emits_one_balanced_sync_pair_around_popup_and_detail() {
        // When implemented: set last_layout and last_detail_layout to
        // Some(non-zero), call teardown_popup, assert exactly one begin_sync /
        // end_sync pair AND that BOTH the popup-clear and the detail-clear
        // bytes sit between them.
    }

    // ---- insertion_text: names from a repository or a tool are data ----

    fn inserted(
        text: &str,
        kind: gc_suggest::SuggestionKind,
        source: gc_suggest::SuggestionSource,
    ) -> Option<String> {
        let suggestion = Suggestion {
            text: text.into(),
            kind,
            source,
            ..Default::default()
        };
        insertion_text(&suggestion, text, gc_buffer::QuoteState::None)
    }

    /// The shell runs the line at a carriage return or a newline, escaped or
    /// not, so a file name with one in it could run a command.
    #[test]
    fn text_with_control_characters_is_never_inserted() {
        use gc_suggest::{SuggestionKind as K, SuggestionSource as S};
        for text in [
            "a\rid\r", "a\nid\n", "a\x1b[A", "a\x03", "a\x7f", "a\u{9b}A",
        ] {
            for (kind, source) in [
                (K::FilePath, S::Filesystem),
                (K::GitBranch, S::Git),
                (K::ProviderValue, S::Script),
                (K::Subcommand, S::Spec),
            ] {
                assert_eq!(inserted(text, kind, source), None, "{text:?} as {kind:?}");
            }
        }
    }

    #[test]
    fn git_refs_are_escaped() {
        use gc_suggest::{SuggestionKind as K, SuggestionSource as S};
        for kind in [K::GitBranch, K::GitTag, K::GitRemote] {
            assert_eq!(
                inserted("x;id${IFS}`id`", kind, S::Git).as_deref(),
                Some(r"x\;id\$\{IFS\}\`id\`")
            );
            assert_eq!(
                inserted("feature/login-2", kind, S::Git).as_deref(),
                Some("feature/login-2")
            );
        }
    }

    #[test]
    fn tool_output_cannot_start_a_command() {
        use gc_suggest::{SuggestionKind as K, SuggestionSource as S};
        for source in [S::Script, S::Provider] {
            for text in [
                "a;id", "a&id", "a|id", "$(id)", "`id`", "\"\";id", "a>b", "<(id)",
            ] {
                let out = inserted(text, K::ProviderValue, source).unwrap();
                assert_eq!(
                    out,
                    shell_escape_for_context(text, gc_buffer::QuoteState::None),
                    "{text:?}"
                );
            }
            // A generator may quote its own values or offer a glob.
            for text in ["\"two words\"", "src/*", "build:prod", "user@host"] {
                assert_eq!(
                    inserted(text, K::ProviderValue, source).as_deref(),
                    Some(text)
                );
            }
        }
    }

    #[test]
    fn spec_text_is_inserted_as_written() {
        use gc_suggest::{SuggestionKind as K, SuggestionSource as S};
        assert_eq!(
            inserted("$(cat file)", K::EnumValue, S::Spec).as_deref(),
            Some("$(cat file)")
        );
        assert_eq!(
            inserted("$HOME", K::EnvVar, S::Env).as_deref(),
            Some("$HOME")
        );
    }

    /// `!` starts a history expansion.
    #[test]
    fn shell_escape_unquoted_escapes_history_expansion() {
        let out = shell_escape_for_context("a!id", gc_buffer::QuoteState::None);
        assert_eq!(out, r"a\!id");
    }

    #[test]
    fn accepting_a_name_with_a_carriage_return_sends_nothing() {
        let mut handler = make_handler();
        let parser = Arc::new(Mutex::new(TerminalParser::new(24, 80)));
        parser
            .lock()
            .unwrap()
            .state_mut()
            .predict_command_buffer("cat ".into(), 4);
        handler.suggestions = vec![Suggestion {
            text: "a\rid\r".into(),
            kind: gc_suggest::SuggestionKind::FilePath,
            source: gc_suggest::SuggestionSource::Filesystem,
            ..Default::default()
        }];
        handler.visible = true;
        handler.overlay.selected = Some(0);
        assert!(handler.accept_suggestion(&parser).is_empty());
        let mut out = Vec::new();
        assert!(handler.accept_with_chaining(&parser, &mut out).is_empty());
    }

    // ---- insert values ----

    fn insert_value_handler(insert_value: &str) -> InputHandler {
        make_selected_handler(Suggestion {
            text: "--message".into(),
            kind: gc_suggest::SuggestionKind::Flag,
            source: gc_suggest::SuggestionSource::Spec,
            insert_value: Some(insert_value.into()),
            ..Default::default()
        })
    }

    fn accept_bytes(handler: &mut InputHandler, buffer: &str) -> Vec<u8> {
        handler.accept_with_chaining(&parser_with_buffer(buffer), &mut Vec::new())
    }

    #[test]
    fn insert_value_puts_the_cursor_at_its_placeholder() {
        let mut handler = insert_value_handler("--message '{cursor}'");
        assert_eq!(
            accept_bytes(&mut handler, "git commit --m"),
            b"\x7f\x7f\x7f--message ''\x1b[D"
        );
    }

    #[test]
    fn insert_value_with_a_control_character_is_refused() {
        for value in ["a\rid\r", "{cursor}\n", "a\x1b[A"] {
            assert!(accept_bytes(&mut insert_value_handler(value), "t ").is_empty());
        }
    }

    /// Only a spec author's text may be shell syntax.
    #[test]
    fn insert_value_from_a_generator_is_escaped() {
        let mut handler = insert_value_handler("a;id {cursor}");
        handler.suggestions[0].source = gc_suggest::SuggestionSource::Script;
        assert_eq!(accept_bytes(&mut handler, "t "), br"a\;id\ ");
    }

    #[test]
    fn insert_value_inside_an_open_quote_is_the_plain_text() {
        let mut handler = insert_value_handler("'{cursor}'");
        assert_eq!(
            accept_bytes(&mut handler, "t \"--m"),
            b"\x7f\x7f\x7f--message"
        );
    }

    #[test]
    fn a_separator_asks_for_the_value() {
        let mut handler = insert_value_handler("--message=");
        assert_eq!(accept_bytes(&mut handler, "t "), b"--message=");
        assert!(handler.has_pending_trigger());
    }

    #[test]
    fn accepting_an_attached_value_keeps_the_flag() {
        let mut handler = make_selected_handler(Suggestion {
            text: "always".into(),
            ..Default::default()
        });
        assert_eq!(
            accept_bytes(&mut handler, "ls --color=al"),
            b"\x7f\x7falways "
        );
    }

    #[test]
    fn accept_and_enter_only_inserts_what_must_not_run() {
        let press = |s: Suggestion| {
            let mut handler = make_selected_handler(s);
            let key = KeyEvent::Enter;
            handler.process_key_visible(&key, &parser_with_buffer("rm "), &mut Vec::new())
        };
        let flag = Suggestion {
            text: "-r".into(),
            ..Default::default()
        };
        assert_eq!(press(flag.clone()), b"-r\r");
        assert_eq!(
            press(Suggestion {
                is_dangerous: true,
                ..flag.clone()
            }),
            b"-r "
        );
        assert_eq!(
            press(Suggestion {
                insert_value: Some("-r /".into()),
                ..flag
            }),
            b"-r /"
        );
    }

    // ---- shell_escape_for_context unit tests ----

    #[test]
    fn shell_escape_unquoted_escapes_whitespace_and_metacharacters() {
        let out = shell_escape_for_context("My Folder/file.txt", gc_buffer::QuoteState::None);
        assert_eq!(out, r"My\ Folder/file.txt");

        let out = shell_escape_for_context("a$b`c|d", gc_buffer::QuoteState::None);
        assert_eq!(out, r"a\$b\`c\|d");
    }

    #[test]
    fn shell_escape_unquoted_identity_for_safe_chars() {
        let out = shell_escape_for_context("plain_file.txt", gc_buffer::QuoteState::None);
        assert_eq!(out, "plain_file.txt");
    }

    #[test]
    fn shell_escape_unquoted_leading_tilde_is_not_escaped() {
        // A leading `~` must survive bare so the shell still expands it to
        // $HOME. Escaping it (`\~`) makes the shell treat it as a literal
        // tilde and the `cd` fails. `/` is always left unescaped.
        let out = shell_escape_for_context("~/Documents/file", gc_buffer::QuoteState::None);
        assert_eq!(out, "~/Documents/file");
    }

    #[test]
    fn shell_escape_unquoted_mid_word_tilde_is_escaped() {
        // A non-leading `~` is not subject to tilde expansion, so it stays
        // escaped (parity with the historical metacharacter handling).
        let out = shell_escape_for_context("a~b", gc_buffer::QuoteState::None);
        assert_eq!(out, r"a\~b");
    }

    #[test]
    fn shell_escape_unquoted_escapes_glob_brace_and_hash() {
        // Glob (* ? [ ]), brace ({ }), and comment (#) chars must all be
        // backslashed so an accepted path is taken literally, not expanded.
        // Avoids a leading `~` per the tilde rule above.
        let out = shell_escape_for_context("a*b?c[d]e{f}g#i", gc_buffer::QuoteState::None);
        assert_eq!(out, r"a\*b\?c\[d\]e\{f\}g\#i");
    }

    #[test]
    fn shell_escape_empty_input_is_unchanged_for_all_quote_states() {
        assert_eq!(
            shell_escape_for_context("", gc_buffer::QuoteState::None),
            ""
        );
        assert_eq!(
            shell_escape_for_context("", gc_buffer::QuoteState::SingleQuoted),
            ""
        );
        assert_eq!(
            shell_escape_for_context("", gc_buffer::QuoteState::DoubleQuoted),
            ""
        );
    }

    // ---- current_word_raw_start unit tests ----

    #[test]
    fn raw_word_start_plain_word() {
        // "cat My" — current word "My" starts at byte 4.
        let buf = "cat My";
        assert_eq!(current_word_raw_start(buf, buf.len()), 4);
    }

    #[test]
    fn raw_word_start_includes_backslash_escapes() {
        // "cd My\ Folder/" — the on-screen word starts at byte 3 and the
        // whole `My\ Folder/` span (backslash included) is one word.
        let buf = r"cd My\ Folder/";
        assert_eq!(current_word_raw_start(buf, buf.len()), 3);
        // On-screen char span = 11 (`My\ Folder/`), NOT the decoded 10.
        let start = current_word_raw_start(buf, buf.len());
        assert_eq!(buf[start..].chars().count(), 11);
    }

    #[test]
    fn raw_word_start_includes_opening_single_quote() {
        // "cat 'My Fo" — open single quote suppresses the space boundary, so
        // the raw word starts at the opening quote (byte 4).
        let buf = "cat 'My Fo";
        assert_eq!(current_word_raw_start(buf, buf.len()), 4);
        let start = current_word_raw_start(buf, buf.len());
        // On-screen span `'My Fo` = 6 chars (opening quote + "My Fo").
        assert_eq!(buf[start..].chars().count(), 6);
    }

    #[test]
    fn raw_word_start_at_word_boundary_is_cursor() {
        // Trailing space => empty current word => span start == cursor.
        let buf = "cat ";
        assert_eq!(current_word_raw_start(buf, buf.len()), buf.len());
    }

    #[test]
    fn shell_escape_single_quoted_leaves_spaces_alone() {
        let out =
            shell_escape_for_context("My Folder/file.txt", gc_buffer::QuoteState::SingleQuoted);
        assert_eq!(out, "My Folder/file.txt");
    }

    #[test]
    fn shell_escape_single_quoted_close_reopens_internal_apostrophe() {
        let out = shell_escape_for_context("don't.txt", gc_buffer::QuoteState::SingleQuoted);
        assert_eq!(out, r"don'\''t.txt");
    }

    #[test]
    fn shell_escape_double_quoted_escapes_only_special_quad() {
        // Inside double quotes, only " \ $ ` are special; spaces stay literal.
        let out = shell_escape_for_context(
            "My Folder/$VAR-`cmd`-\"q\"-\\b",
            gc_buffer::QuoteState::DoubleQuoted,
        );
        assert_eq!(out, r#"My Folder/\$VAR-\`cmd\`-\"q\"-\\b"#);
    }

    // ---- shell escape applied at the accept call site ----

    /// Drive a parser to report a known command buffer via OSC 7770 so the
    /// accept-time `parse_command_context` sees the expected state. Returns
    /// the parser ready for `handler.accept_suggestion(&parser)`.
    fn parser_with_buffer(buffer: &str) -> Arc<Mutex<gc_parser::TerminalParser>> {
        let parser = Arc::new(Mutex::new(gc_parser::TerminalParser::new(24, 80)));
        let cursor = buffer.chars().count();
        let osc = format!("\x1b]7770;{cursor};{buffer}\x07");
        parser.lock().unwrap().process_bytes(osc.as_bytes());
        parser
    }

    fn path_suggestion(text: &str, kind: SuggestionKind) -> Suggestion {
        Suggestion {
            text: text.to_string(),
            kind,
            source: SuggestionSource::Filesystem,
            ..Default::default()
        }
    }

    #[test]
    fn accept_path_with_spaces_is_shell_escaped() {
        let handler = make_selected_handler(path_suggestion(
            "My Folder/file.txt",
            SuggestionKind::FilePath,
        ));
        let parser = parser_with_buffer("cat My");

        let bytes = handler.accept_suggestion(&parser);
        let s = String::from_utf8_lossy(&bytes);
        assert!(
            s.contains(r"My\ Folder/file.txt"),
            "unquoted accept must backslash-escape spaces; got bytes={:?}",
            s
        );
        // Defensive: the un-escaped form is NOT present (otherwise the
        // shell would word-split into 'My' + 'Folder/file.txt').
        assert!(
            !s.contains("My Folder/file.txt"),
            "unescaped path must not appear in accept bytes: {:?}",
            s
        );
    }

    #[test]
    fn accept_path_in_single_quotes_is_not_backslash_escaped() {
        // Buffer ends inside an unclosed single quote: tokenizer reports
        // quote_state = SingleQuoted, so spaces are already preserved as
        // literal — backslash-escaping them would inject a stray '\'.
        let handler = make_selected_handler(path_suggestion(
            "My Folder/file.txt",
            SuggestionKind::FilePath,
        ));
        let parser = parser_with_buffer("cat 'My");

        let bytes = handler.accept_suggestion(&parser);
        let s = String::from_utf8_lossy(&bytes);
        assert!(
            !s.contains(r"\ "),
            "single-quoted accept must NOT backslash-escape spaces; got bytes={:?}",
            s
        );
        assert!(
            s.contains("My Folder/file.txt"),
            "raw path text expected inside single quotes; got bytes={:?}",
            s
        );
        // Full reconstruction: only the in-quote partial `My` (2 chars) is
        // deleted; the opening `'` is preserved so the bare path stays quoted.
        // Pre-fix this deleted the quote too -> `cat My Folder/file.txt`.
        assert_eq!(
            s,
            format!("{}My Folder/file.txt", "\u{7f}".repeat(2)),
            "single-quoted accept must preserve the opening quote and insert bare text"
        );
    }

    #[test]
    fn chaining_uses_escaped_buffer() {
        // After accepting a directory, the chaining path predicts the
        // post-acceptance buffer state so the next suggestion round sees
        // the SAME bytes the shell will see. Without the escape applied
        // here, the engine reads "cd My Folder/" (3 tokens) while the
        // shell sees "cd My\ Folder/" (2 tokens) — the next completion
        // resolves the wrong directory.
        let mut handler =
            make_selected_handler(path_suggestion("My Folder/", SuggestionKind::Directory));
        let parser = parser_with_buffer("cd My");

        let mut stdout = Vec::new();
        let _ = handler.accept_with_chaining(&parser, &mut stdout);

        let predicted = parser
            .lock()
            .unwrap()
            .state()
            .command_buffer()
            .map(|s| s.to_string())
            .unwrap_or_default();
        assert!(
            predicted.contains(r"My\ Folder/"),
            "chaining predicted buffer must use escaped path; got {:?}",
            predicted
        );
    }

    /// Count leading 0x7F (backspace) bytes at the front of an accept payload.
    fn leading_backspaces(bytes: &[u8]) -> usize {
        bytes.iter().take_while(|&&b| b == 0x7F).count()
    }

    #[test]
    fn accept_deletes_on_screen_width_of_escaped_word_not_decoded() {
        // Regression (code-reviewer-2): when the on-screen buffer already
        // contains backslash escapes, the backspace count must match the RAW
        // on-screen span, not the tokenizer-decoded current_word. Here the
        // on-screen word `My\ Folder/` is 11 chars while the decoded word
        // `My Folder/` is 10 — using 10 would leave a stray char.
        let handler =
            make_selected_handler(path_suggestion("My Folder/sub/", SuggestionKind::Directory));
        let parser = parser_with_buffer(r"cd My\ Folder/");

        let bytes = handler.accept_suggestion(&parser);
        assert_eq!(
            leading_backspaces(&bytes),
            r"My\ Folder/".chars().count(),
            "must delete the full on-screen (escaped) word width, got bytes={:?}",
            String::from_utf8_lossy(&bytes)
        );
    }

    #[test]
    fn accept_deletes_partial_word_inside_open_single_quote_preserves_quote() {
        // Regression (code-reviewer-1): the on-screen word `'My Fo` includes the
        // OPENING quote, but that quote is structural — the single-quoted escape
        // arm emits bare text assuming the quote survives. The delete span must
        // therefore stop AFTER the opening quote, covering only the in-quote
        // partial word `My Fo` (5 chars), and the opening `'` must be preserved.
        // (Previously this deleted all 6 chars including the quote, dropping it
        // and unquoting the space -> `cat My Folder/file.txt`, which the shell
        // word-splits into 3 args.)
        let handler = make_selected_handler(path_suggestion(
            "My Folder/file.txt",
            SuggestionKind::FilePath,
        ));
        let parser = parser_with_buffer("cat 'My Fo");

        let bytes = handler.accept_suggestion(&parser);
        assert_eq!(
            leading_backspaces(&bytes),
            "My Fo".chars().count(),
            "must delete only the in-quote partial word, preserving the opening quote; got bytes={:?}",
            String::from_utf8_lossy(&bytes)
        );
        // Full reconstruction: 5 backspaces erase `My Fo`, leaving `cat '`, then
        // the bare (un-backslashed) path is typed inside the surviving quote.
        let s = String::from_utf8_lossy(&bytes);
        assert_eq!(
            s,
            format!("{}My Folder/file.txt", "\u{7f}".repeat(5)),
            "resulting accept bytes must keep the opening quote and insert bare text"
        );
    }

    #[test]
    fn double_chain_into_space_dir_deletes_full_escaped_word() {
        // Full chaining happy path: accept `My Folder/` (dir) so the predicted
        // buffer becomes `cd My\ Folder/`, then accept a child. The second
        // accept's leading-backspace count must equal the on-screen width of
        // the escaped word `My\ Folder/`, not the decoded `My Folder/`.
        let mut handler =
            make_selected_handler(path_suggestion("My Folder/", SuggestionKind::Directory));
        let parser = parser_with_buffer("cd My");

        let mut stdout = Vec::new();
        let _ = handler.accept_with_chaining(&parser, &mut stdout);

        let predicted = parser
            .lock()
            .unwrap()
            .state()
            .command_buffer()
            .map(|s| s.to_string())
            .unwrap_or_default();
        assert!(
            predicted.contains(r"My\ Folder/"),
            "precondition: chaining must predict escaped buffer; got {:?}",
            predicted
        );

        // Simulate the user selecting a child on the now-visible popup, then
        // accepting it. The second accept reads the predicted (escaped) buffer.
        handler.suggestions = vec![path_suggestion("My Folder/sub/", SuggestionKind::Directory)];
        handler.overlay.selected = Some(0);
        let bytes = handler.accept_suggestion(&parser);
        assert_eq!(
            leading_backspaces(&bytes),
            r"My\ Folder/".chars().count(),
            "second accept must delete the full on-screen escaped word; got bytes={:?}",
            String::from_utf8_lossy(&bytes)
        );
    }

    #[test]
    fn chaining_inside_open_double_quote_preserves_opening_quote() {
        // Regression (pr-test-analyzer-1): the chaining predicted-buffer
        // reconstruction (accept_with_chaining) was only exercised by UNQUOTED
        // directory chains. A quoted-directory chain routes a non-None
        // old_quote through `current_word_delete_start` at the predict slice
        // (`predicted.push_str(&buffer[..word_start_bytes])`). The opening `"`
        // is structural and `escaped_replacement` is bare text relying on it
        // surviving, so the predicted buffer must KEEP the opening quote and
        // leave the space literal inside the quote — no backslash inserted.
        // If the predict path dropped the quote, the next suggestion round
        // would read an unquoted buffer and resolve the wrong directory.
        let mut handler =
            make_selected_handler(path_suggestion("My Folder/", SuggestionKind::Directory));
        let parser = parser_with_buffer("cd \"My");

        let mut stdout = Vec::new();
        let _ = handler.accept_with_chaining(&parser, &mut stdout);

        let predicted = parser
            .lock()
            .unwrap()
            .state()
            .command_buffer()
            .map(|s| s.to_string())
            .unwrap_or_default();
        // Exact reconstruction: opening `"` preserved, space left literal
        // inside the quote, no backslash inserted. NOT a `.contains` check.
        assert_eq!(
            predicted, "cd \"My Folder/",
            "double-quoted chaining predicted buffer must keep the opening quote \
             and leave the space literal (no backslash); got {:?}",
            predicted
        );
    }

    #[test]
    fn chaining_inside_open_single_quote_preserves_opening_quote() {
        // Single-quote variant of the above (pr-test-analyzer-1). Inside an
        // open single quote spaces are already literal, so the bare path is
        // inserted unescaped and the opening `'` survives in the predicted
        // buffer used to drive the next suggestion round.
        let mut handler =
            make_selected_handler(path_suggestion("My Folder/", SuggestionKind::Directory));
        let parser = parser_with_buffer("cd 'My");

        let mut stdout = Vec::new();
        let _ = handler.accept_with_chaining(&parser, &mut stdout);

        let predicted = parser
            .lock()
            .unwrap()
            .state()
            .command_buffer()
            .map(|s| s.to_string())
            .unwrap_or_default();
        assert_eq!(
            predicted, "cd 'My Folder/",
            "single-quoted chaining predicted buffer must keep the opening quote \
             and leave the space literal (no backslash); got {:?}",
            predicted
        );
    }

    #[test]
    fn accept_inside_open_double_quote_escapes_special_quad_only() {
        // Integration (pr-test-analyzer-6): buffer ends inside an unclosed
        // double quote. A path containing `$` must have the `$` backslashed
        // (double-quote-special) while spaces stay literal (no `\ `).
        let handler =
            make_selected_handler(path_suggestion("My $VAR Dir/", SuggestionKind::Directory));
        let parser = parser_with_buffer("cd \"My $");

        let bytes = handler.accept_suggestion(&parser);
        let s = String::from_utf8_lossy(&bytes);
        assert!(
            s.contains(r"\$VAR"),
            "double-quoted accept must escape `$`; got bytes={:?}",
            s
        );
        assert!(
            !s.contains(r"\ "),
            "double-quoted accept must leave spaces literal (no `\\ `); got bytes={:?}",
            s
        );
        // Full reconstruction (code-reviewer-1): the opening `"` is structural
        // and must survive. Only the in-quote partial `My $` (4 chars) is
        // deleted; the `$` is escaped but spaces stay literal under the quote.
        // Pre-fix the `"` was deleted too -> `cd My \$VAR Dir/` (quote gone).
        assert_eq!(
            s,
            format!("{}My \\$VAR Dir/", "\u{7f}".repeat(4)),
            "double-quoted accept must preserve the opening quote and escape only the special quad"
        );
    }

    // ---- current_word_delete_start unit tests ----

    #[test]
    fn delete_start_unquoted_is_raw_word_start() {
        // Unquoted context: delete span begins at the raw word start (whole
        // on-screen word replaced), identical to pre-fix behavior.
        let buf = "cat My";
        let raw = current_word_raw_start(buf, buf.len());
        assert_eq!(raw, 4);
        assert_eq!(
            current_word_delete_start(buf, raw, buf.len(), gc_buffer::QuoteState::None),
            4
        );
    }

    #[test]
    fn delete_start_open_single_quote_skips_opening_quote() {
        // `cat 'My Fo`: raw word starts at the opening quote (byte 4); the
        // delete span must begin AFTER it (byte 5) so the quote is preserved.
        let buf = "cat 'My Fo";
        let raw = current_word_raw_start(buf, buf.len());
        assert_eq!(raw, 4);
        let start =
            current_word_delete_start(buf, raw, buf.len(), gc_buffer::QuoteState::SingleQuoted);
        assert_eq!(start, 5);
        assert_eq!(&buf[start..], "My Fo");
    }

    #[test]
    fn delete_start_open_double_quote_skips_opening_quote() {
        // `cd "My $`: raw word starts at the opening quote (byte 3); delete
        // span begins after it (byte 4).
        let buf = "cd \"My $";
        let raw = current_word_raw_start(buf, buf.len());
        assert_eq!(raw, 3);
        let start =
            current_word_delete_start(buf, raw, buf.len(), gc_buffer::QuoteState::DoubleQuoted);
        assert_eq!(start, 4);
        assert_eq!(&buf[start..], "My $");
    }

    #[test]
    fn delete_start_quote_opens_mid_word_preserves_only_up_to_quote() {
        // `cat foo'My Fo`: the word starts at `foo` (byte 4) but the quote opens
        // mid-word at byte 7. The delete span must begin after that quote (byte
        // 8), preserving the structural `foo'` prefix, not just the bare quote.
        let buf = "cat foo'My Fo";
        let raw = current_word_raw_start(buf, buf.len());
        assert_eq!(raw, 4);
        let start =
            current_word_delete_start(buf, raw, buf.len(), gc_buffer::QuoteState::SingleQuoted);
        assert_eq!(start, 8);
        assert_eq!(&buf[start..], "My Fo");
    }

    // ---- current_word_raw_start: closing-quote and edge coverage ----

    #[test]
    fn raw_word_start_closed_single_quote_then_more_of_word() {
        // pr-test-analyzer-1: a CLOSED single quote followed by more of the same
        // word. `cd 'a'/My` — the quote opens at byte 3, closes at byte 5, and
        // `/My` continues the same word, so the word start stays at byte 3.
        let buf = "cd 'a'/My";
        let start = current_word_raw_start(buf, buf.len());
        assert_eq!(start, 3);
        assert_eq!(&buf[start..], "'a'/My");
    }

    #[test]
    fn raw_word_start_closed_double_quote_then_new_word() {
        // pr-test-analyzer-1: a CLOSED double quote, then whitespace, then a new
        // word. `cd "x" My` — after the quote closes (byte 5) the space at byte
        // 6 is a boundary, so the current word `My` starts at byte 7.
        let buf = "cd \"x\" My";
        let start = current_word_raw_start(buf, buf.len());
        assert_eq!(start, 7);
        assert_eq!(&buf[start..], "My");
    }

    #[test]
    fn raw_word_start_backslash_escaped_quote_inside_double_quote() {
        // pr-test-analyzer-1: inside double quotes, `\"` is an escaped literal
        // quote that does NOT close the span. `cd "a\"b` stays one open word
        // beginning at the opening quote (byte 3).
        let buf = "cd \"a\\\"b";
        let start = current_word_raw_start(buf, buf.len());
        assert_eq!(start, 3);
        assert_eq!(&buf[start..], "\"a\\\"b");
    }

    #[test]
    fn raw_word_start_multibyte_prefix() {
        // pr-test-analyzer-2: the helper returns a BYTE offset. With a multibyte
        // char before the current word, the offset must land on a char boundary
        // and slice correctly. `café My` — `é` is 2 bytes so `My` starts at
        // byte 6 (c,a,f = 3, é = 2, space = 1).
        let buf = "café My";
        let start = current_word_raw_start(buf, buf.len());
        assert_eq!(start, 6);
        assert_eq!(&buf[start..], "My");
    }

    #[test]
    fn accept_with_multibyte_before_word_counts_char_width_not_bytes() {
        // pr-test-analyzer-2: leading-backspace count is the on-screen CHAR
        // width of the current word, independent of multibyte bytes elsewhere.
        // Buffer `café My` (cursor at end) — current word `My` is 2 chars, so 2
        // backspaces regardless of the 2-byte `é` earlier in the line.
        let handler =
            make_selected_handler(path_suggestion("My Folder/", SuggestionKind::Directory));
        let parser = parser_with_buffer("café My");
        let bytes = handler.accept_suggestion(&parser);
        assert_eq!(
            leading_backspaces(&bytes),
            "My".chars().count(),
            "delete width must be the on-screen char width of the current word; got bytes={:?}",
            String::from_utf8_lossy(&bytes)
        );
    }

    #[test]
    fn raw_word_start_operator_boundary() {
        // pr-test-analyzer-4: the operator word-boundary arm. `ls foo|cat ba`
        // — the pipe at byte 6 is a boundary, then `cat` and a space, so the
        // current word `ba` starts at byte 11.
        let buf = "ls foo|cat ba";
        let start = current_word_raw_start(buf, buf.len());
        assert_eq!(start, 11);
        assert_eq!(&buf[start..], "ba");
    }

    #[test]
    fn raw_word_start_paren_is_not_a_boundary() {
        // code-reviewer-2: `(`/`)` are NOT boundaries (the tokenizer keeps them
        // in current_word). `cat (a)b` — the word `(a)b` begins at byte 4, the
        // paren is part of it, not a split point.
        let buf = "cat (a)b";
        let start = current_word_raw_start(buf, buf.len());
        assert_eq!(start, 4);
        assert_eq!(&buf[start..], "(a)b");
    }

    #[test]
    fn raw_word_start_trailing_backslash_survives() {
        // pr-test-analyzer-5: a dangling trailing `\` (iter.next() returns None)
        // must not panic and the word `foo\` survives. `cat foo\` — word starts
        // at byte 4.
        let buf = "cat foo\\";
        let start = current_word_raw_start(buf, buf.len());
        assert_eq!(start, 4);
        assert_eq!(&buf[start..], "foo\\");
    }
}
