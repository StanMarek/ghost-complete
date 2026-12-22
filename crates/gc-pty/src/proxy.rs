use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gc_parser::{CprOwner, CprToken, TerminalParser};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, Notify};

use gc_config::{Background, GhostConfig};

use gc_suggest::latency;
use gc_suggest::spec_dirs::{resolve_spec_dirs_with_provenance, SpecDirResolution};
use gc_terminal::TerminalProfile;
use portable_pty::PtySize;

use crate::background;
use crate::commands::{new_nonce, CommandRecorder};
use crate::config_watch::{build_auto_themes, build_popup_theme, spawn_config_watcher};
use crate::crash::{self, Panicked};
use crate::cwd_sync::ProcessCwdSync;
use crate::handler::{
    key_to_bytes, InputHandler, Keybindings, OverlayWriteTicket, TriggerPrepared,
};
use crate::input::{KeyEvent, KeyParser};
use crate::passthrough::Passthrough;
use crate::resize::{get_terminal_size, resize_pty};
use crate::spawn::{spawn_shell, SpawnedShell};

/// Upper bound on how long a queued CPR entry may sit before we prune it.
/// A misbehaving terminal that silently drops `CSI 6n` would otherwise leak
/// queue entries forever. A late response after prune lands as
/// `CprAction::DropEmpty` and is forwarded defensively, which is why the
/// threshold is generous.
const CPR_STALE_THRESHOLD: Duration = Duration::from_secs(30);

/// Drop guard that ensures raw mode is always restored, even on panic.
struct RawModeGuard;

impl RawModeGuard {
    fn enable() -> Result<Self> {
        crash::claim_terminal();
        // From here on, dropping the guard undoes both.
        let guard = Self;
        crossterm::terminal::enable_raw_mode().context("failed to enable raw mode")?;
        Ok(guard)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
        crash::release_terminal();
    }
}

fn input_handler_for_resolution(
    resolution: &SpecDirResolution,
    terminal_profile: TerminalProfile,
) -> Result<InputHandler> {
    match InputHandler::new_with_embedded(
        &resolution.dirs,
        terminal_profile.clone(),
        resolution.include_embedded,
    ) {
        Ok(handler) => Ok(handler),
        Err(e) => {
            tracing::warn!("failed to init suggestion engine: {}, trying fallback", e);
            InputHandler::new_with_embedded(
                &[std::path::PathBuf::from(".")],
                terminal_profile,
                true,
            )
            .context("fallback handler also failed — cannot start proxy")
        }
    }
}

/// Run the PTY proxy event loop. This is the main entry point for the proxy.
///
/// Spawns the given shell, enters raw mode, and forwards all I/O between
/// stdin/stdout and the PTY until the shell exits. Keystrokes are routed
/// through the InputHandler for suggestion popup interception.
///
/// Returns the shell's exit code. An `Err` means the proxy did not start and
/// no shell is running (one already spawned has been reaped), so the caller
/// can run the shell itself. The same goes for a panic.
pub async fn run_proxy(shell: &OsStr, args: &[OsString], config: &GhostConfig) -> Result<i32> {
    // Detect terminal capabilities
    let terminal_profile = gc_terminal::TerminalProfile::detect();
    crash::set_terminal_description(format!(
        "{} (rendering: {}, prompt marks: {})",
        terminal_profile.terminal(),
        terminal_profile.render_strategy(),
        terminal_profile.prompt_detection()
    ));
    if matches!(
        terminal_profile.terminal(),
        gc_terminal::Terminal::Unknown(_)
    ) {
        tracing::warn!(
            terminal = %terminal_profile.terminal(),
            "running on unsupported terminal — cursor save/restore may not work correctly"
        );
        eprintln!(
            "ghost-complete: WARNING — {} is not a tested terminal. \
             Popup rendering may not work correctly.\n\
             Supported terminals: {}",
            terminal_profile.terminal(),
            gc_terminal::Terminal::supported_terminals().join(", ")
        );
    } else {
        tracing::info!(
            terminal = %terminal_profile.terminal(),
            render = %terminal_profile.render_strategy(),
            prompt = %terminal_profile.prompt_detection(),
            "terminal profile detected"
        );
    }

    // Gate unknown terminals behind experimental flag.
    // All known terminals (see `Terminal::supported_terminals`) work without
    // any flag. Only Unknown terminals need multi_terminal = true.
    if should_fallback_to_shell(
        terminal_profile.terminal(),
        config.experimental.multi_terminal,
    ) {
        anyhow::bail!(
            "{} is not a supported terminal.\n\
             To try anyway, add to ~/.config/ghost-complete/config.toml:\n\n  \
             [experimental]\n  \
             multi_terminal = true\n",
            terminal_profile.terminal()
        );
    }

    // Check what the config can get wrong before anything has side effects.
    let keybindings =
        Keybindings::from_config(&config.keybindings).context("invalid keybindings")?;
    let theme = build_popup_theme(config, Background::Dark).context("invalid theme")?;
    let auto_themes = build_auto_themes(config).context("invalid theme")?;
    let command_recorder = CommandRecorder::from_config(&config.history)?;

    // Log tmux detection and propagate recursion guard to future panes
    if std::env::var("TMUX").is_ok() {
        tracing::info!("tmux session detected — running inside tmux pane");
        if let Ok(output) = std::process::Command::new("tmux").arg("-V").output() {
            let version = String::from_utf8_lossy(&output.stdout);
            tracing::info!("tmux version: {}", version.trim());
        }
        // Propagate GHOST_COMPLETE_ACTIVE into the tmux session env so future
        // panes inherit it. init.zsh uses PPID + GHOST_COMPLETE_PANE for its
        // recursion check (not this variable), but session-level propagation
        // covers edge cases (respawn-pane, programmatic pane creation) and
        // lets script generators detect the proxy context.
        match std::process::Command::new("tmux")
            .args(["setenv", "GHOST_COMPLETE_ACTIVE", "1"])
            .output()
        {
            Ok(output) if !output.status.success() => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                tracing::warn!(
                    "tmux setenv failed (exit {}): {}",
                    output.status,
                    stderr.trim()
                );
            }
            Err(e) => tracing::warn!("failed to run tmux setenv: {}", e),
            _ => {}
        }
    }

    // Registered before the shell starts, so that this can't fail with a
    // shell running, and a hangup that arrives during startup isn't lost.
    let mut sigwinch =
        signal(SignalKind::window_change()).context("failed to register SIGWINCH handler")?;
    let mut sigterm =
        signal(SignalKind::terminate()).context("failed to register SIGTERM handler")?;
    let mut sighup = signal(SignalKind::hangup()).context("failed to register SIGHUP handler")?;

    // Enter raw mode with a drop guard so it's ALWAYS restored
    let raw_guard = RawModeGuard::enable()?;

    // Without it, the shell reports neither its environment nor commands.
    let report_nonce = new_nonce();
    let SpawnedShell {
        master,
        child,
        mut reader,
        writer,
    } = spawn_shell(shell, args, report_nonce.as_deref())?;
    let shell = RunningShell(child);
    crash::test_panic("startup");

    // Initialize terminal parser with current screen dimensions
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let mut parser = TerminalParser::new(rows, cols);
    if let Some(nonce) = report_nonce {
        parser.state_mut().accept_reports(nonce);
    }
    let parser = Arc::new(Mutex::new(parser));

    // Resolve spec directories from config, preserving whether runtime should
    // supplement them with embedded specs.
    let spec_dir_resolution = resolve_spec_dirs_with_provenance(&config.paths.spec_dirs);

    gc_suggest::providers::brew::set_brew_search_cap(config.experimental.brew_search_cap);

    // The suggestion engine is built after the shell starts so that loading
    // specs overlaps the shell's own startup. That makes it the one setup
    // step whose failure has to take the shell down with it.
    let handler = match input_handler_for_resolution(&spec_dir_resolution, terminal_profile) {
        Ok(handler) => handler,
        Err(e) => {
            drop(raw_guard);
            shell.reap(ShutdownCause::Terminated);
            return Err(e);
        }
    };
    let mut handler = handler
        .with_keybindings(keybindings)
        .with_theme(theme)
        .with_popup_config(config.popup.max_visible)
        .with_popup_widths(config.popup.min_width, config.popup.max_width)
        .with_description_box(
            config.popup.description_box,
            config.popup.description_box_max_width,
            config.popup.description_box_lines,
            config.popup.description_box_debounce_ms,
        )
        .with_feedback_dismiss_ms(config.popup.feedback_dismiss_ms)
        .with_trigger_chars(&config.trigger.auto_chars)
        .with_auto_trigger(config.trigger.auto_trigger)
        .with_render_block_ms(config.popup.render_block_ms as u64)
        .with_tab_accepts_top(config.popup.tab_accepts_top)
        .with_suggest_config(
            config.suggest.max_results,
            config.suggest.providers.commands,
            config.suggest.max_history_results,
            config.suggest.providers.filesystem,
            config.suggest.providers.specs,
            config.suggest.providers.git,
            config.suggest.providers.js_runtime,
            config.suggest.generator_timeout_ms,
        )
        .with_match_mode(config.suggest.match_mode)
        .with_ranking(config.suggest.ranking.clone())
        .with_zoxide_cd(config.suggest.providers.zoxide_cd)
        .with_fallback(gc_suggest::providers::command_completion::Sources {
            cobra: config.suggest.providers.cobra_probe,
            clap: config.suggest.providers.clap_complete.clone(),
            zsh: config.suggest.providers.zsh_fallback,
        })
        .with_aws_sdk_config(
            config.experimental.aws_sdk_provider,
            config.experimental.aws_sdk_fallback_to_cli,
        );
    handler.set_wrap_navigation(config.popup.wrap_navigation);
    handler.set_ghost_text(config.popup.ghost_text);
    handler.configure_previews(&config.popup);
    handler.set_command_recorder(command_recorder);
    handler.set_auto_themes(auto_themes);
    let dynamic_notify = handler.dynamic_notify();
    let feedback_notify = handler.feedback_tick_notify();
    let detail_notify = handler.detail_redraw_notify();
    // Background sweep task for the spec cache. Held in scope for the
    // duration of the proxy event loop; dropped when run_proxy returns,
    // which cancels the task.
    let _spec_cache_sweep = handler.spawn_spec_cache_sweep(config.suggest.spec_cache.clone());
    let handler = Arc::new(Mutex::new(handler));
    let passthrough = Arc::new(Passthrough::new(Arc::clone(&handler)));

    // Config hot-reload: watch config.toml for changes
    let config_watcher_handle = if let Some(config_dir) = gc_config::config_dir() {
        let config_path = config_dir.join("config.toml");
        match spawn_config_watcher(
            config_path,
            Arc::clone(&handler),
            Arc::clone(&parser),
            Arc::clone(&passthrough),
        ) {
            Ok(handle) => Some(handle),
            Err(e) => {
                tracing::warn!("failed to start config watcher: {e}");
                None
            }
        }
    } else {
        None
    };

    // Debounce task: fires suggestions after a typing pause
    let debounce_notify = Arc::new(Notify::new());
    let delay_ms = config.trigger.delay_ms;

    let debounce_handle = if delay_ms > 0 {
        let notify = Arc::clone(&debounce_notify);
        let handler_d = Arc::clone(&handler);
        let parser_d = Arc::clone(&parser);
        Some(spawn_contained(
            "debounce task",
            &passthrough,
            debounce_loop(notify, handler_d, parser_d, delay_ms),
        ))
    } else {
        None
    };

    // Task E: dynamic merge loop — renders script generator results when shell is idle.
    let handler_for_merge = Arc::clone(&handler);
    let parser_for_merge = Arc::clone(&parser);
    let merge_handle = spawn_contained(
        "merge task",
        &passthrough,
        dynamic_merge_loop(dynamic_notify, handler_for_merge, parser_for_merge),
    );

    let handler_for_feedback = Arc::clone(&handler);
    let feedback_handle = spawn_contained(
        "feedback task",
        &passthrough,
        feedback_tick_loop(feedback_notify, handler_for_feedback),
    );

    // Detail-box debounce loop: re-renders the popup after the
    // description-box debounce window expires so the box catches up to a
    // settled selection.
    let handler_for_detail = Arc::clone(&handler);
    let parser_for_detail = Arc::clone(&parser);
    let detail_handle = spawn_contained(
        "description box task",
        &passthrough,
        detail_redraw_loop(detail_notify, handler_for_detail, parser_for_detail),
    );

    let latency_handle = tokio::spawn(async {
        let mut ticks = tokio::time::interval(LATENCY_SAVE_INTERVAL);
        ticks.tick().await; // the first one is immediate
        loop {
            ticks.tick().await;
            let _ = tokio::task::spawn_blocking(save_latency).await;
        }
    });

    // Channel to signal that one of the I/O tasks has finished, and why
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<ShutdownCause>(1);

    if config.theme.is_auto() {
        background::query(&parser);
    }

    // Task A: stdin → PTY (user keystrokes to shell, with popup interception)
    let mut input = InputRelay {
        pty_writer: writer,
        key_parser: KeyParser::new(),
        keys: VecDeque::new(),
        read_at: Instant::now(),
        parser: Arc::clone(&parser),
        handler: Arc::clone(&handler),
        passthrough: Arc::clone(&passthrough),
    };
    let stdin_exit = ExitReport::new(shutdown_tx.clone());
    let stdin_handle = tokio::task::spawn_blocking(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 4096];
        let cause = loop {
            let n = match stdin.read(&mut buf) {
                Ok(0) => break ShutdownCause::TerminalLost, // EOF
                Ok(n) => n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break ShutdownCause::TerminalLost,
            };
            if let Err(cause) = input.relay(&buf[..n]) {
                break cause;
            }
        };
        stdin_exit.finish(cause);
    });

    // Task B: PTY → stdout (shell output to terminal)
    let mut output = OutputRelay {
        parser: Arc::clone(&parser),
        handler: Arc::clone(&handler),
        passthrough: Arc::clone(&passthrough),
        debounce_notify: Arc::clone(&debounce_notify),
        delay_ms,
        pending_trigger: PendingTrigger::new(),
        private_osc_filter: PrivateOscFilter::default(),
        process_cwd: ProcessCwdSync::new(),
    };
    let stdout_exit = ExitReport::new(shutdown_tx.clone());
    let stdout_handle = tokio::task::spawn_blocking(move || {
        let mut buf = [0u8; 8192];
        let cause = loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break ShutdownCause::ShellExited, // PTY closed
                Ok(n) => n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break ShutdownCause::ShellExited,
            };
            if let Err(cause) = output.relay(&buf[..n]) {
                break cause;
            }
        };
        stdout_exit.finish(cause);
    });

    // Drop the sender we cloned from — we only need the ones in the tasks
    drop(shutdown_tx);

    // Task C: Signal handling, on the handlers registered before the spawn.
    //
    // Wait for either an I/O task to finish or a signal. Closing the terminal
    // readies the I/O and SIGHUP branches together and `select!` picks one at
    // random, so both must lead to the same outcome.
    let cause = loop {
        tokio::select! {
            cause = shutdown_rx.recv() => {
                // `None`: both I/O tasks died without reporting (panic).
                let cause = cause.unwrap_or(ShutdownCause::TerminalLost);
                tracing::debug!(?cause, "I/O task finished, shutting down");
                break cause;
            }
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM, shutting down");
                break ShutdownCause::Terminated;
            }
            _ = sighup.recv() => {
                tracing::info!("received SIGHUP, shutting down");
                break ShutdownCause::TerminalLost;
            }
            _ = sigwinch.recv() => {
                crash::test_panic("main-loop");
                match get_terminal_size() {
                    Ok(size) => {
                        if let Err(e) = resize_pty(master.as_ref(), size) {
                            tracing::warn!("failed to resize PTY: {}", e);
                        }
                        if passthrough.is_engaged() {
                            continue;
                        }
                        match crash::contain("resize", || relayout(&parser, &handler, size)) {
                            Ok(Flow::Done) => {}
                            Ok(Flow::Stop(cause)) => break cause,
                            Ok(Flow::Degrade) | Err(Panicked) => passthrough.engage("resize"),
                        }
                    }
                    Err(e) => {
                        tracing::warn!("failed to get terminal size for resize: {}", e);
                    }
                }
            }
        }
    };

    // Clean up: abort I/O tasks (they'll be blocked on reads)
    stdin_handle.abort();
    stdout_handle.abort();
    merge_handle.abort();
    feedback_handle.abort();
    detail_handle.abort();
    latency_handle.abort();
    if let Some(h) = debounce_handle {
        h.abort();
    }
    if let Some(h) = config_watcher_handle {
        h.shutdown();
    }

    // Note: we do NOT clean up `tmux setenv GHOST_COMPLETE_ACTIVE` on exit.
    // Multiple panes share the session env, so the first pane to exit would
    // remove it for all others. Leaving it set is harmless — init.zsh's tmux
    // branch uses PPID + GHOST_COMPLETE_PANE, not this variable.

    // Abort any in-flight dynamic generator task and flush frecency. The
    // frecency store has a lock of its own, so what it holds is good even if
    // the handler crashed.
    let _ = crash::contain("shutdown", || {
        let mut h = lock_recovering(&handler);
        h.abort_dynamic_task();
        h.flush_frecency();
    });

    // Only after a normal exit: otherwise the terminal is gone, or Task B may
    // still hold stdout and make us wait for it.
    if cause == ShutdownCause::ShellExited {
        background::stop_watching();
    }

    // Return the terminal to cooked mode *before* the bounded reap below, so
    // nobody stares at a broken prompt while we wait for the shell.
    drop(raw_guard);

    // The user already has their terminal back.
    let _ = crash::contain("shutdown", save_latency);

    // Reap the shell. Never a plain `wait()`: we still hold the PTY master,
    // so a shell that hasn't exited on its own never sees a hangup and would
    // block us forever (#185).
    Ok(shell.reap(cause))
}

/// How often a running session saves its latency statistics, in case it never
/// gets to shut down.
const LATENCY_SAVE_INTERVAL: Duration = Duration::from_secs(5 * 60);

fn save_latency() {
    if let Err(e) = latency::save_session() {
        tracing::warn!("failed to save latency statistics: {e}");
    }
}

/// Run one of the suggestion path's loops as a task. If it panics, the proxy
/// falls back to passthrough.
fn spawn_contained(
    component: &'static str,
    passthrough: &Arc<Passthrough>,
    task: impl Future<Output = ()> + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    let passthrough = Arc::clone(passthrough);
    tokio::spawn(async move {
        if crash::contain_future(component, task).await.is_err() {
            passthrough.engage(component);
        }
    })
}

/// Bring the parser and the popup in line with a new terminal size.
fn relayout(
    parser: &Arc<Mutex<TerminalParser>>,
    handler: &Arc<Mutex<InputHandler>>,
    size: PtySize,
) -> Flow {
    let Ok(mut p) = parser.lock() else {
        return Flow::Degrade;
    };
    p.state_mut().update_dimensions(size.rows, size.cols);
    drop(p);

    // Dismiss popup if visible, then write cleanup through the epoch gate so
    // stale resize cleanup cannot land after newer shell output invalidated
    // popup ownership.
    let mut render_buf = Vec::new();
    let render_ticket = {
        let Ok(mut h) = handler.lock() else {
            return Flow::Degrade;
        };
        h.handle_resize(parser, &mut render_buf);
        h.overlay_write_ticket()
    };
    if let Err(e) = write_overlay_if_current(handler, render_ticket, &render_buf) {
        tracing::debug!("signal overlay write/flush failed: {e}");
        return Flow::Stop(ShutdownCause::TerminalLost);
    }
    Flow::Done
}

/// How handling a chunk or a key on the suggestion path went.
enum Flow {
    Done,
    /// Whoever holds a poisoned lock panicked: switch to passthrough. What
    /// hasn't been forwarded yet still has to be.
    Degrade,
    Stop(ShutdownCause),
}

/// Reports to the main loop that an I/O task ended, even by a panic: with the
/// other one still running, nothing else would notice.
struct ExitReport {
    tx: mpsc::Sender<ShutdownCause>,
    cause: ShutdownCause,
}

impl ExitReport {
    fn new(tx: mpsc::Sender<ShutdownCause>) -> Self {
        Self {
            tx,
            cause: ShutdownCause::TerminalLost,
        }
    }

    /// Report `cause`, by dropping `self`.
    fn finish(mut self, cause: ShutdownCause) {
        self.cause = cause;
    }
}

impl Drop for ExitReport {
    fn drop(&mut self) {
        let _ = self.tx.try_send(self.cause);
    }
}

/// Task A's state: user keystrokes to the shell, with popup interception.
struct InputRelay {
    pty_writer: Box<dyn Write + Send>,
    key_parser: KeyParser,
    /// Keys of the current chunk that haven't been dealt with yet. They
    /// survive a panic, so none is lost.
    keys: VecDeque<KeyEvent>,
    /// When the current chunk was read.
    read_at: Instant,
    parser: Arc<Mutex<TerminalParser>>,
    handler: Arc<Mutex<InputHandler>>,
    passthrough: Arc<Passthrough>,
}

impl InputRelay {
    fn relay(&mut self, chunk: &[u8]) -> Result<(), ShutdownCause> {
        if self.passthrough.is_engaged() {
            return self.relay_untouched(chunk);
        }
        self.read_at = Instant::now();
        self.key_parser
            .expect_background_reply(background::awaiting_reply(&self.parser));
        let Ok(keys) = crash::contain("stdin task", || self.key_parser.parse(chunk)) else {
            self.passthrough.engage("stdin task");
            return self.relay_untouched(chunk);
        };
        self.keys = keys.into();

        match crash::contain("stdin task", || self.process_keys()) {
            Ok(Flow::Done) => Ok(()),
            Ok(Flow::Stop(cause)) => Err(cause),
            Ok(Flow::Degrade) | Err(Panicked) => {
                self.passthrough.engage("stdin task");
                while let Some(key) = self.keys.pop_front() {
                    self.forward_untouched(&key)?;
                }
                Ok(())
            }
        }
    }

    fn relay_untouched(&mut self, chunk: &[u8]) -> Result<(), ShutdownCause> {
        // The answer to a cursor position or background color request we sent
        // before the crash may still arrive. The shell must not see it, so
        // look for it.
        let (awaits_own_cpr, background_queried) = {
            let mut p = lock_recovering(&self.parser);
            let state = p.state_mut();
            state.prune_stale_cpr(CPR_STALE_THRESHOLD);
            let queried = state.colors_mut().awaiting_own_background();
            (state.awaits_own_cpr(), queried)
        };
        self.key_parser.expect_background_reply(background_queried);
        if awaits_own_cpr || background_queried.is_some() {
            for key in self.key_parser.parse(chunk) {
                self.forward_untouched(&key)?;
            }
            return Ok(());
        }
        let mut bytes = self.key_parser.take_pending();
        bytes.extend_from_slice(chunk);
        self.write_to_shell(&bytes)
    }

    fn forward_untouched(&mut self, key: &KeyEvent) -> Result<(), ShutdownCause> {
        if let KeyEvent::CursorPositionReport(row, col) = *key {
            let action = dispatch_cpr_response(lock_recovering(&self.parser).state_mut(), row, col);
            if matches!(action, CprAction::SyncOurs(..)) {
                return Ok(());
            }
            return self.write_to_shell(format!("\x1b[{row};{col}R").as_bytes());
        }
        if matches!(key, KeyEvent::BackgroundReport(_)) {
            let owner = lock_recovering(&self.parser)
                .state_mut()
                .colors_mut()
                .claim_background_reply();
            if owner == Some(CprOwner::Ours) {
                return Ok(());
            }
        }
        self.write_to_shell(&key_to_bytes(key))
    }

    fn write_to_shell(&mut self, bytes: &[u8]) -> Result<(), ShutdownCause> {
        write_pty_or_shutdown(self.pty_writer.as_mut(), bytes, "forward input untouched")
            .map_err(|_| ShutdownCause::ShellExited)
    }

    fn process_keys(&mut self) -> Flow {
        while let Some(key) = self.keys.front().cloned() {
            match self.process_key(&key) {
                Flow::Done => {}
                other => return other,
            }
        }
        Flow::Done
    }

    /// Deal with the key at the front of `self.keys`, removing it at the
    /// point from which it must not be forwarded again.
    fn process_key(&mut self, key: &KeyEvent) -> Flow {
        if matches!(
            key,
            KeyEvent::BackgroundReport(_) | KeyEvent::ColorSchemeReport(_)
        ) {
            // About to be claimed, see below.
            self.keys.pop_front();
            let forward =
                background::handle_report(key, &self.parser, &self.handler).unwrap_or_default();
            if !forward.is_empty()
                && write_pty_or_shutdown(
                    self.pty_writer.as_mut(),
                    forward,
                    "forward terminal color report",
                )
                .is_err()
            {
                return Flow::Stop(ShutdownCause::ShellExited);
            }
            return Flow::Done;
        }

        // CPR (Cursor Position Report) responses arrive here
        // from the real terminal. If we sent the request, consume
        // it for cursor sync. Otherwise forward it through the
        // PTY so programs like atuin/crossterm receive it.
        if let KeyEvent::CursorPositionReport(row, col) = key {
            let action = {
                let mut p = match self.parser.lock() {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("parser mutex poisoned in stdin task: {e}");
                        return Flow::Degrade;
                    }
                };
                dispatch_cpr_response(p.state_mut(), *row, *col)
            };
            // Claimed: forwarding it again after a panic would claim another.
            self.keys.pop_front();
            match action {
                CprAction::SyncOurs(r, c) => {
                    // Deliberate re-acquire after the claim-only
                    // lock above. Narrowing the hold keeps parser
                    // contention off the dispatch decision; the
                    // sync below is the only path that needs the
                    // lock again.
                    let mut p = match self.parser.lock() {
                        Ok(p) => p,
                        Err(e) => {
                            tracing::warn!("parser mutex poisoned in stdin task: {e}");
                            return Flow::Degrade;
                        }
                    };
                    let state = p.state_mut();
                    if state.validate_cpr_coordinates(r, c) {
                        tracing::debug!(
                            row = r,
                            col = c,
                            "CPR response — syncing cursor position (ours)"
                        );
                        state.set_cursor_from_report(r, c);
                    } else {
                        // Cached screen dimensions are stale (e.g. a
                        // SIGWINCH was missed or the proxy was
                        // launched into a tty whose size later
                        // changed without a kernel notification).
                        // Re-query the real terminal size and update
                        // the parser, then re-validate. If the new
                        // size accommodates the report, accept it
                        // and let the deficit reset on the next
                        // trigger. Otherwise drop the stale deficit
                        // anyway — accumulating it under a wrong
                        // size makes the popup drift further with
                        // every render.
                        let (old_rows, old_cols) = state.screen_dimensions();
                        let recovered = match get_terminal_size() {
                            Ok(size) if (size.rows, size.cols) != (old_rows, old_cols) => {
                                state.update_dimensions(size.rows, size.cols);
                                // Only the parser dimensions are
                                // updated here — `master` lives in
                                // the outer task and the PTY-resize
                                // path is owned by the SIGWINCH
                                // handler. Updating the parser is
                                // sufficient to unblock CPR
                                // validation and stop the popup
                                // from drifting; the shell-side
                                // PTY size will reconcile on the
                                // next real SIGWINCH. The next
                                // popup render that uses the new
                                // dimensions only writes through
                                // the terminal (not the PTY), so
                                // there is no hard correctness
                                // dependency on the PTY size for
                                // this branch.
                                tracing::warn!(
                                    old_rows,
                                    old_cols,
                                    new_rows = size.rows,
                                    new_cols = size.cols,
                                    "CPR row/col exceeded cached screen — re-queried \
                                     terminal size and updated parser dimensions"
                                );
                                if state.validate_cpr_coordinates(r, c) {
                                    state.set_cursor_from_report(r, c);
                                    true
                                } else {
                                    false
                                }
                            }
                            Ok(_) => false,
                            Err(e) => {
                                tracing::warn!(
                                    "failed to re-query terminal size on CPR mismatch: {e}"
                                );
                                false
                            }
                        };
                        if !recovered {
                            let (screen_rows, screen_cols) = state.screen_dimensions();
                            tracing::warn!(
                                row = r,
                                col = c,
                                screen_rows,
                                screen_cols,
                                "CPR coordinates out of screen bounds — dropping \
                                 stale overlay scroll deficit defensively"
                            );
                            drop(p);
                            if let Ok(mut h) = self.handler.lock() {
                                h.invalidate_overlay_scroll_deficit();
                            }
                        }
                    }
                }
                CprAction::ForwardToPty(r, c) => {
                    tracing::debug!(row = r, col = c, "CPR response — forwarding to PTY (shell)");
                    let cpr = format!("\x1b[{r};{c}R");
                    if write_pty_or_shutdown(
                        self.pty_writer.as_mut(),
                        cpr.as_bytes(),
                        "forward shell CPR response",
                    )
                    .is_err()
                    {
                        return Flow::Stop(ShutdownCause::ShellExited);
                    }
                }
                CprAction::DropEmpty(r, c) => {
                    tracing::warn!(
                        row = r,
                        col = c,
                        "CPR response with empty queue — forwarding defensively"
                    );
                    let cpr = format!("\x1b[{r};{c}R");
                    if write_pty_or_shutdown(
                        self.pty_writer.as_mut(),
                        cpr.as_bytes(),
                        "forward defensive CPR response",
                    )
                    .is_err()
                    {
                        return Flow::Stop(ShutdownCause::ShellExited);
                    }
                }
            }
            return Flow::Done;
        }

        latency::keystroke(self.read_at);

        // Handler writes popup rendering into a buffer instead of
        // locking stdout for the entire loop (which would deadlock
        // with Task B's stdout writes).
        let mut render_buf = Vec::new();
        let (forward, render_ticket) = {
            let mut h = match self.handler.lock() {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("handler mutex poisoned in stdin task: {e}");
                    return Flow::Degrade;
                }
            };
            let forward = h.process_key(key, &self.parser, &mut render_buf);
            (forward, h.overlay_write_ticket())
        };
        if !render_buf.is_empty() {
            if let Err(e) = write_overlay_if_current(&self.handler, render_ticket, &render_buf) {
                tracing::debug!("Task A overlay write/flush failed: {e}");
                return Flow::Stop(ShutdownCause::TerminalLost);
            }
        }
        self.keys.pop_front();
        if !forward.is_empty()
            && write_pty_or_shutdown(self.pty_writer.as_mut(), &forward, "forward terminal input")
                .is_err()
        {
            return Flow::Stop(ShutdownCause::ShellExited);
        }
        Flow::Done
    }
}

/// Task B's state: shell output to the terminal, watched for triggers.
struct OutputRelay {
    parser: Arc<Mutex<TerminalParser>>,
    handler: Arc<Mutex<InputHandler>>,
    passthrough: Arc<Passthrough>,
    debounce_notify: Arc<Notify>,
    delay_ms: u64,
    pending_trigger: PendingTrigger,
    private_osc_filter: PrivateOscFilter,
    process_cwd: ProcessCwdSync,
}

/// How far a chunk of shell output got before a panic.
#[derive(Default)]
struct OutputProgress {
    written: bool,
    cpr_token: Option<CprToken>,
}

impl OutputRelay {
    fn relay(&mut self, chunk: &[u8]) -> Result<(), ShutdownCause> {
        // In passthrough too: the shell integration keeps sending us private
        // frames that the terminal must not see.
        let filtered = self.private_osc_filter.filter(chunk);
        let mut progress = OutputProgress::default();

        if !self.passthrough.is_engaged() {
            match crash::contain("stdout task", || {
                self.process(chunk, &filtered, &mut progress)
            }) {
                Ok(Flow::Done) => return Ok(()),
                Ok(Flow::Stop(cause)) => return Err(cause),
                Ok(Flow::Degrade) | Err(Panicked) => self.passthrough.engage("stdout task"),
            }
            if progress.written {
                return Ok(());
            }
            // The request this entry stands for was never sent.
            if let Some(token) = progress.cpr_token {
                lock_recovering(&self.parser)
                    .state_mut()
                    .rollback_cpr(token);
            }
        }

        // Another task may have engaged passthrough a moment ago and not have
        // got round to the popup. Clear it before the output moves it.
        self.passthrough.take_down_popup();
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&filtered)
            .and_then(|()| stdout.flush())
            .map_err(|_| ShutdownCause::TerminalLost)
    }

    fn process(&mut self, chunk: &[u8], filtered: &[u8], progress: &mut OutputProgress) -> Flow {
        // Feed bytes through the VT parser to track terminal state
        let (
            needs_cpr,
            display_dirty,
            is_whole,
            viewport_scrolls,
            rearm_scheme_reports,
            command_events,
        ) = {
            let mut p = match self.parser.lock() {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("parser mutex poisoned in stdout task: {e}");
                    return Flow::Degrade;
                }
            };
            crash::test_panic("shell-output");
            p.process_bytes(chunk);
            let state = p.state_mut();
            (
                state.take_cursor_sync_requested(),
                state.take_display_dirty(),
                state.is_between_sequences(),
                state.take_viewport_scroll_count(),
                state.colors_mut().take_scheme_rearm(),
                state.take_command_events(),
            )
        };

        // Lock ordering: take the parser lock to enqueue Ours, drop
        // it BEFORE acquiring stdout. Task A holds parser briefly to
        // pop the queue head; nesting (stdout → parser) here would
        // deadlock the moment Task A tried to acquire parser while
        // Task B held stdout.
        let cpr_token = if needs_cpr {
            match self.parser.lock() {
                Ok(mut p) => Some(p.state_mut().enqueue_cpr(CprOwner::Ours)),
                Err(e) => {
                    tracing::warn!(
                        "parser mutex poisoned before CPR enqueue: {e} \
                         — skipping CPR"
                    );
                    None
                }
            }
        } else {
            None
        };
        // If we couldn't enqueue (poisoned mutex), don't emit the
        // CSI 6n — sending without a queue entry would make Task A
        // forward our response to the PTY.
        let send_cpr = cpr_token.is_some();
        progress.cpr_token = cpr_token;

        let mut cleanup = Vec::new();
        if display_dirty || viewport_scrolls > 0 || !is_whole {
            match self.handler.lock() {
                Ok(mut h) => {
                    h.handle_terminal_output(&mut cleanup, display_dirty, viewport_scrolls);
                    if !is_whole {
                        h.unfinished_output(&mut cleanup);
                    }
                }
                Err(e) => {
                    tracing::warn!("handler mutex poisoned before terminal output cleanup: {e}");
                    return Flow::Degrade;
                }
            }
        }

        let write_result: std::io::Result<()> = {
            let mut stdout = std::io::stdout().lock();
            stdout
                .write_all(&cleanup)
                .and_then(|()| stdout.write_all(filtered))
                .and_then(|()| {
                    if rearm_scheme_reports {
                        stdout.write_all(background::SCHEME_REPORTS_ON)
                    } else {
                        Ok(())
                    }
                })
                .and_then(|()| {
                    if send_cpr {
                        tracing::debug!("sending CPR request (CSI 6n)");
                        stdout.write_all(b"\x1b[6n").and_then(|()| stdout.flush())
                    } else {
                        stdout.flush()
                    }
                })
        };

        progress.written = true;

        if let Err(e) = write_result {
            // Rollback: the CSI 6n didn't reach the terminal (or we
            // can't prove it did), so no response will arrive. Remove
            // the orphan entry before it shifts dispatch alignment
            // for every subsequent CPR.
            if let Some(token) = cpr_token {
                match self.parser.lock() {
                    Ok(mut p) => {
                        if !p.state_mut().rollback_cpr(token) {
                            // Benign race: write reported failure but the
                            // bytes already reached the terminal, which
                            // responded; Task A claimed the entry before
                            // we got here. No orphan, no action needed.
                            tracing::debug!("CPR rollback no-op — entry already claimed by Task A");
                        }
                    }
                    Err(poison_err) => {
                        tracing::error!(
                            "parser mutex poisoned during CPR rollback: {poison_err} \
                             — orphan entry leaked, exiting Task B"
                        );
                        return Flow::Degrade;
                    }
                }
            }
            tracing::debug!("Task B stdout write/flush failed: {e}");
            return Flow::Stop(ShutdownCause::TerminalLost);
        }

        {
            let dropped = match self.parser.lock() {
                Ok(mut p) => p.state_mut().prune_stale_cpr(CPR_STALE_THRESHOLD),
                Err(e) => {
                    tracing::warn!("parser mutex poisoned during CPR prune: {e}");
                    0
                }
            };
            if dropped > 0 {
                tracing::warn!(dropped, "pruned stale CPR queue entries");
            }
        }

        // After the output, which writing them to disk must not hold up.
        if !command_events.is_empty() {
            match self.handler.lock() {
                Ok(mut h) => command_events.into_iter().for_each(|e| h.command_event(e)),
                Err(e) => {
                    tracing::warn!("handler mutex poisoned before command events: {e}");
                    return Flow::Degrade;
                }
            }
        }

        let (buffer_dirty, buffer_pending_display) = {
            match self.parser.lock() {
                Ok(mut p) => {
                    let state = p.state_mut();
                    (state.take_buffer_dirty(), state.buffer_pending_display())
                }
                Err(e) => {
                    tracing::warn!("parser mutex poisoned in stdout task: {e}");
                    return Flow::Degrade;
                }
            }
        };

        if buffer_dirty {
            let mut render_buf = Vec::new();
            let render_ticket = {
                let mut h = match self.handler.lock() {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!("handler mutex poisoned in stdout task: {e}");
                        return Flow::Degrade;
                    }
                };
                h.line_reported();
                let had_pending_trigger = h.has_pending_trigger();
                let action = buffer_dirty_action(
                    had_pending_trigger,
                    self.delay_ms,
                    h.auto_trigger_enabled(),
                    h.is_debounce_suppressed(),
                    buffer_pending_display,
                );
                if had_pending_trigger {
                    h.clear_trigger_request();
                }
                match action {
                    BufferDirtyAction::Immediate(Action::Trigger) => {
                        self.pending_trigger
                            .clear_for_supersede("immediate Trigger");
                        h.trigger(&self.parser, &mut render_buf);
                    }
                    BufferDirtyAction::Immediate(Action::Debounce) => {
                        self.pending_trigger
                            .clear_for_supersede("immediate Debounce");
                        self.debounce_notify.notify_one();
                    }
                    BufferDirtyAction::Defer(action) => {
                        self.pending_trigger.stash(action);
                    }
                    BufferDirtyAction::Ignore => {
                        self.pending_trigger.clear_for_supersede("Ignore");
                    }
                }
                h.overlay_write_ticket()
            };
            if !render_buf.is_empty() {
                if let Err(e) = write_overlay_if_current(&self.handler, render_ticket, &render_buf)
                {
                    tracing::debug!("Task B overlay write/flush failed: {e}");
                    return Flow::Stop(ShutdownCause::TerminalLost);
                }
            }
        }

        if self.pending_trigger.is_pending() && !buffer_pending_display {
            let mut render_buf = Vec::new();
            let render_ticket = {
                let mut h = match self.handler.lock() {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!("handler mutex poisoned in stdout task: {e}");
                        return Flow::Degrade;
                    }
                };
                let resolved = self
                    .pending_trigger
                    .resolve(h.auto_trigger_enabled(), h.is_debounce_suppressed());
                match resolved {
                    Some(Action::Trigger) => {
                        h.trigger(&self.parser, &mut render_buf);
                    }
                    Some(Action::Debounce) => {
                        self.debounce_notify.notify_one();
                    }
                    None => {}
                }
                h.overlay_write_ticket()
            };
            if !render_buf.is_empty() {
                if let Err(e) = write_overlay_if_current(&self.handler, render_ticket, &render_buf)
                {
                    tracing::debug!("Task B deferred overlay write/flush failed: {e}");
                    return Flow::Stop(ShutdownCause::TerminalLost);
                }
            }
        }

        // CD/env chaining: trigger suggestions on CWD or exported env changes,
        // gated by auto_trigger.
        let (cwd_dirty, shell_env_dirty, reported_cwd) = {
            match self.parser.lock() {
                Ok(mut p) => {
                    let state = p.state_mut();
                    let cwd_dirty = state.take_cwd_dirty();
                    let reported_cwd = if cwd_dirty {
                        state
                            .cwd()
                            .cloned()
                            .zip(state.cwd_host().map(str::to_owned))
                    } else {
                        None
                    };
                    (cwd_dirty, state.take_shell_env_dirty(), reported_cwd)
                }
                Err(e) => {
                    tracing::warn!("parser mutex poisoned in stdout task: {e}");
                    return Flow::Degrade;
                }
            }
        };

        // Independent of auto_trigger: multiplexers read our process cwd.
        if let Some((path, host)) = reported_cwd {
            self.process_cwd.follow(&host, &path);
        }

        if cwd_dirty || shell_env_dirty {
            let mut render_buf = Vec::new();
            let render_ticket = {
                let mut h = match self.handler.lock() {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!("handler mutex poisoned in stdout task: {e}");
                        return Flow::Degrade;
                    }
                };
                if h.auto_trigger_enabled() {
                    h.trigger(&self.parser, &mut render_buf);
                }
                h.overlay_write_ticket()
            };
            if !render_buf.is_empty() {
                if let Err(e) = write_overlay_if_current(&self.handler, render_ticket, &render_buf)
                {
                    tracing::debug!("Task B overlay write/flush failed: {e}");
                    return Flow::Stop(ShutdownCause::TerminalLost);
                }
            }
        }

        // Poll for dynamic (script generator) results — non-blocking.
        {
            let mut render_buf = Vec::new();
            let render_ticket = {
                let mut h = match self.handler.lock() {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!("handler mutex poisoned in stdout task: {e}");
                        return Flow::Degrade;
                    }
                };
                h.try_merge_dynamic(&self.parser, &mut render_buf);
                h.output_written(&self.parser, &mut render_buf);
                h.overlay_write_ticket()
            };
            if !render_buf.is_empty() {
                if let Err(e) = write_overlay_if_current(&self.handler, render_ticket, &render_buf)
                {
                    tracing::debug!("Task B overlay write/flush failed: {e}");
                    return Flow::Stop(ShutdownCause::TerminalLost);
                }
            }
        }
        Flow::Done
    }
}

/// Lock state that only needs to be readable, even if a panic interrupted a
/// change to it.
fn lock_recovering<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why the main loop stopped, which decides how the shell is reaped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownCause {
    /// The PTY reached EOF (or rejected a write): the shell has exited, so
    /// reaping it is immediate.
    ShellExited,
    /// Our terminal is gone (SIGHUP, EOF on stdin, a failed stdout write), or
    /// an I/O task died so we can no longer relay it. Nobody will ever drive
    /// the shell again: hang it up now, as a terminal emulator does when its
    /// window closes.
    TerminalLost,
    /// We are stopping on our own (SIGTERM, or startup failed after the
    /// spawn), so hang the shell up too.
    Terminated,
}

/// How long the shell gets to exit on its own, after its PTY closed or after
/// SIGHUP, before `wait_with_timeout` kills it.
const SHELL_EXIT_GRACE: Duration = Duration::from_secs(2);

/// The shell child. Dropping it hangs the shell up and reaps it, so that a
/// panic in [`run_proxy`] doesn't leave a shell behind when the caller starts
/// another one in the proxy's place.
struct RunningShell(Box<dyn portable_pty::Child + Send + Sync>);

impl RunningShell {
    fn reap(self, cause: ShutdownCause) -> i32 {
        let mut shell = std::mem::ManuallyDrop::new(self);
        reap_shell(shell.0.as_mut(), cause)
    }
}

impl Drop for RunningShell {
    fn drop(&mut self) {
        reap_shell(self.0.as_mut(), ShutdownCause::Terminated);
    }
}

/// Reap the shell, hanging it up first unless it has already exited.
///
/// The hangup is what a terminal emulator delivers when its window closes:
/// SIGHUP, on which the shell passes SIGHUP on to its jobs, runs its exit
/// hooks and saves history. It gets `SHELL_EXIT_GRACE` for that; only a
/// shell still alive afterwards is killed.
fn reap_shell(child: &mut (dyn portable_pty::Child + Send + Sync), cause: ShutdownCause) -> i32 {
    if cause != ShutdownCause::ShellExited {
        if let Some(pid) = child.process_id() {
            // SAFETY: plain kill(2). Nothing has reaped the child yet, so
            // `pid` still names the shell.
            if unsafe { libc::kill(pid as libc::pid_t, libc::SIGHUP) } != 0 {
                tracing::warn!(
                    "failed to hang up shell: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
    }
    wait_with_timeout(child, SHELL_EXIT_GRACE)
}

/// Poll `try_wait` until `deadline`, then `kill()` (SIGHUP, then SIGKILL
/// ~200 ms later) and re-poll with a bounded reap deadline. Returns the
/// shell's exit code (portable-pty reports death by signal as 1), or 143 if
/// the child is still alive after the reap deadline.
///
/// Every wait path is bounded — no plain blocking `wait()`, because a shell
/// that never sees a hangup never exits.
fn wait_with_timeout(
    child: &mut (dyn portable_pty::Child + Send + Sync),
    deadline: Duration,
) -> i32 {
    let poll_interval = Duration::from_millis(50);
    let reap_deadline = Duration::from_millis(500);
    let pid = child.process_id();

    if let Some(code) = poll_until(child, deadline, poll_interval) {
        return code;
    }

    if let Err(e) = child.kill() {
        tracing::warn!("failed to kill shell on shutdown: {e}");
    }

    if let Some(code) = poll_until(child, reap_deadline, poll_interval) {
        return code;
    }

    tracing::error!(
        "shell pid={:?} survived kill and {}ms reap deadline; proxy exiting with 143, process may be orphaned",
        pid,
        reap_deadline.as_millis()
    );
    143
}

/// Poll `try_wait` until the child exits or `deadline` elapses. Returns
/// `Some(exit_code)` if the child reaped before the deadline, `None` otherwise.
fn poll_until(
    child: &mut (dyn portable_pty::Child + Send + Sync),
    deadline: Duration,
    poll_interval: Duration,
) -> Option<i32> {
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.exit_code().try_into().unwrap_or(1)),
            Ok(None) => {
                if start.elapsed() >= deadline {
                    return None;
                }
                std::thread::sleep(poll_interval);
            }
            Err(e) => {
                tracing::warn!("try_wait failed during shutdown: {e}");
                return None;
            }
        }
    }
}

#[derive(Debug, Default)]
struct PrivateOscFilter {
    state: PrivateOscFilterState,
}

#[derive(Debug, Default)]
enum PrivateOscFilterState {
    #[default]
    Normal,
    Esc,
    CodeAcc {
        acc: Vec<u8>,
    },
    Strip,
    StripEsc,
}

impl PrivateOscFilter {
    /// OSC codes considered Ghost-Complete-private. These are produced by
    /// `shell/ghost-complete.zsh` for the proxy's consumption only and MUST
    /// NOT reach the terminal. The proxy's `gc-parser` dispatches these
    /// frames for state updates before this filter runs; the bytes themselves
    /// remain in the stream until this filter strips them so the terminal
    /// never sees them.
    ///
    /// Per ADR 0003: 7770 is the legacy raw buffer (deprecated; parser still
    /// accepts it with a one-shot warning) and 7772 is the percent-encoded
    /// buffer report. 7771 is the prompt-boundary fallback (defined inline in
    /// `gc-parser`'s performer and emitted by `shell/ghost-complete.zsh`; see
    /// `docs/ARCHITECTURE.md`). 7773 is the env snapshot (see
    /// `docs/ARCHITECTURE.md`). Per ADR 0007: 7774 is the runtime diagnostic
    /// frame. Per ADR 0010: 7775 reports commands, and carries a secret.
    const PRIVATE_CODES: &'static [&'static [u8]] =
        &[b"7770", b"7771", b"7772", b"7773", b"7774", b"7775"];

    fn filter(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());

        for &byte in input {
            match self.state {
                PrivateOscFilterState::Normal => {
                    if byte == 0x1b {
                        self.state = PrivateOscFilterState::Esc;
                    } else {
                        out.push(byte);
                    }
                }
                PrivateOscFilterState::Esc => {
                    if byte == b']' {
                        self.state = PrivateOscFilterState::CodeAcc { acc: Vec::new() };
                    } else {
                        out.push(0x1b);
                        out.push(byte);
                        self.state = PrivateOscFilterState::Normal;
                    }
                }
                PrivateOscFilterState::CodeAcc { ref mut acc } => {
                    if byte.is_ascii_digit() {
                        if acc.len() >= 5 {
                            // Too long to be one of our codes; flush as non-private.
                            out.extend_from_slice(b"\x1b]");
                            out.extend_from_slice(acc);
                            out.push(byte);
                            self.state = PrivateOscFilterState::Normal;
                        } else {
                            acc.push(byte);
                        }
                    } else if byte == b';' || byte == 0x07 {
                        let is_private = Self::PRIVATE_CODES.contains(&acc.as_slice());
                        if is_private {
                            self.state = if byte == 0x07 {
                                PrivateOscFilterState::Normal
                            } else {
                                PrivateOscFilterState::Strip
                            };
                        } else {
                            // Non-private OSC: flush prefix and byte unchanged.
                            out.extend_from_slice(b"\x1b]");
                            out.extend_from_slice(acc);
                            out.push(byte);
                            self.state = PrivateOscFilterState::Normal;
                        }
                    } else if byte == 0x1b {
                        // ESC inside an OSC. If `acc` is a private code, this
                        // ESC begins an ST terminator (`ESC \`) for a private
                        // frame with no `;` payload (e.g. `\x1b]7773\x1b\\`):
                        // drop everything and let StripEsc consume the `\`.
                        // Otherwise it's a bare ESC in a non-private OSC —
                        // flush the prefix and re-enter Esc for the next byte.
                        if Self::PRIVATE_CODES.contains(&acc.as_slice()) {
                            self.state = PrivateOscFilterState::StripEsc;
                        } else {
                            out.extend_from_slice(b"\x1b]");
                            out.extend_from_slice(acc);
                            self.state = PrivateOscFilterState::Esc;
                        }
                    } else {
                        // Anything else: not a GC-private OSC.
                        out.extend_from_slice(b"\x1b]");
                        out.extend_from_slice(acc);
                        out.push(byte);
                        self.state = PrivateOscFilterState::Normal;
                    }
                }
                PrivateOscFilterState::Strip => {
                    if byte == 0x07 {
                        self.state = PrivateOscFilterState::Normal;
                    } else if byte == 0x1b {
                        self.state = PrivateOscFilterState::StripEsc;
                    }
                }
                PrivateOscFilterState::StripEsc => {
                    if byte == b'\\' {
                        self.state = PrivateOscFilterState::Normal;
                    } else if byte != 0x1b {
                        self.state = PrivateOscFilterState::Strip;
                    }
                }
            }
        }

        out
    }
}

/// What the dispatcher should do with a single suggestion-relevant action,
/// independent of timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// Fire suggestions synchronously. Bypasses `debounce_suppressed` because
    /// the variant is only produced by paths that already cleared that gate —
    /// `has_pending_trigger=true` (returns Trigger before the suppression
    /// check) or `delay_ms == 0` (only reached when the suppression check
    /// returned false).
    Trigger,
    /// Notify the debounce loop; the loop re-checks suppression at fire time.
    Debounce,
}

/// Outcome of `buffer_dirty_action` — three-way split over the action axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BufferDirtyAction {
    /// Apply the action immediately; the display has caught up to the buffer report.
    Immediate(Action),
    /// Stash the action until the parser observes a display-changing byte;
    /// ensures popup geometry is computed against a current cursor.
    Defer(Action),
    /// Drop the buffer event (auto-trigger disabled, or debounce suppressed
    /// with no pending user-trigger to bypass it).
    Ignore,
}

fn buffer_dirty_action(
    has_pending_trigger: bool,
    delay_ms: u64,
    auto_trigger_enabled: bool,
    debounce_suppressed: bool,
    buffer_pending_display: bool,
) -> BufferDirtyAction {
    if !auto_trigger_enabled {
        return BufferDirtyAction::Ignore;
    }
    if has_pending_trigger {
        return if buffer_pending_display {
            BufferDirtyAction::Defer(Action::Trigger)
        } else {
            BufferDirtyAction::Immediate(Action::Trigger)
        };
    }
    if debounce_suppressed {
        return BufferDirtyAction::Ignore;
    }
    if delay_ms == 0 {
        if buffer_pending_display {
            BufferDirtyAction::Defer(Action::Trigger)
        } else {
            BufferDirtyAction::Immediate(Action::Trigger)
        }
    } else if buffer_pending_display {
        BufferDirtyAction::Defer(Action::Debounce)
    } else {
        BufferDirtyAction::Immediate(Action::Debounce)
    }
}

/// Single-slot stash for a deferred `Action`. Encapsulates the three
/// invariants that the stdout task relies on:
///
/// 1. `stash` unconditionally overwrites — a newer buffer event always
///    reflects newer cursor geometry, so merging or keeping the old entry
///    would let stale geometry win.
/// 2. `resolve` always drains the slot when present, even when gating drops
///    the action — leaving an entry behind would let it fire on a later
///    redraw cycle that no longer matches the user's intent.
/// 3. The asymmetry between Trigger and Debounce on debounce-suppression is
///    documented on `resolve` — Trigger came from a code path that already
///    bypassed the suppression check, so re-checking here would lose the
///    invariant.
#[derive(Debug, Default)]
struct PendingTrigger(Option<Action>);

impl PendingTrigger {
    fn new() -> Self {
        Self(None)
    }

    /// Stash a deferred action. Logs at trace when an existing stash is
    /// overwritten so a developer can correlate "the popup didn't fire"
    /// with a defer-overwrites-defer race.
    fn stash(&mut self, action: Action) {
        if let Some(prior) = self.0 {
            tracing::trace!(?prior, new = ?action, "PendingTrigger: overwriting prior stash");
        } else {
            tracing::trace!(new = ?action, "PendingTrigger: stashing");
        }
        self.0 = Some(action);
    }

    fn is_pending(&self) -> bool {
        self.0.is_some()
    }

    /// Clear the slot if a fresher non-Defer action superseded it. Logs at
    /// trace so a Defer(Trigger)→Debounce/Ignore demotion is visible at
    /// `RUST_LOG=trace`.
    fn clear_for_supersede(&mut self, reason: &'static str) {
        if let Some(prior) = self.0.take() {
            tracing::trace!(?prior, reason, "PendingTrigger: clearing on supersede");
        }
    }

    /// Drain the slot if non-empty. Returns None when auto_trigger is
    /// disabled. Returns None for a stashed Debounce when debounce is
    /// suppressed; a stashed Trigger always survives (it originated from
    /// a path — `has_pending_trigger` or `delay_ms == 0` — that already
    /// bypasses `debounce_suppressed`, so re-checking would lose the
    /// user-explicit-trigger-bypasses-debounce invariant).
    fn resolve(&mut self, auto_trigger_enabled: bool, debounce_suppressed: bool) -> Option<Action> {
        let action = self.0.take()?;
        if !auto_trigger_enabled {
            tracing::trace!(?action, "PendingTrigger: dropped (auto_trigger disabled)");
            return None;
        }
        match action {
            Action::Trigger => {
                tracing::trace!("PendingTrigger: fired Trigger");
                Some(Action::Trigger)
            }
            Action::Debounce => {
                if debounce_suppressed {
                    tracing::trace!("PendingTrigger: dropped Debounce (suppressed)");
                    None
                } else {
                    tracing::trace!("PendingTrigger: fired Debounce");
                    Some(Action::Debounce)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayWriteOutcome {
    Empty,
    Written,
    Stale,
}

fn write_pty_or_shutdown(
    pty_writer: &mut dyn Write,
    bytes: &[u8],
    operation: &'static str,
) -> std::io::Result<()> {
    pty_writer
        .write_all(bytes)
        .and_then(|()| pty_writer.flush())
        .map_err(|e| {
            tracing::debug!(operation, "PTY write/flush failed: {e}");
            e
        })
}

pub(crate) fn write_overlay_if_current(
    handler: &Arc<Mutex<InputHandler>>,
    ticket: OverlayWriteTicket,
    render_buf: &[u8],
) -> std::io::Result<OverlayWriteOutcome> {
    write_overlay_if_current_using(handler, ticket, render_buf, |buf| {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(buf).and_then(|()| stdout.flush())
    })
}

fn write_overlay_if_current_using(
    handler: &Arc<Mutex<InputHandler>>,
    ticket: OverlayWriteTicket,
    render_buf: &[u8],
    write_render_buf: impl FnOnce(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<OverlayWriteOutcome> {
    if render_buf.is_empty() {
        return Ok(OverlayWriteOutcome::Empty);
    }

    let mut h = match handler.lock() {
        Ok(h) => h,
        Err(e) => {
            // Not an `Err`: callers take that for a lost terminal, and the
            // shell must survive a panic in the suggestion path.
            tracing::warn!("overlay write skipped (handler lock poisoned): {e}");
            return Ok(OverlayWriteOutcome::Stale);
        }
    };
    if h.is_retired() {
        return Ok(OverlayWriteOutcome::Stale);
    }
    if h.output_epoch() != ticket.epoch {
        tracing::trace!(
            render_epoch = ticket.epoch,
            current_epoch = h.output_epoch(),
            "dropping stale overlay render"
        );
        h.discard_overlay_ownership_after_stale_write(ticket);
        return Ok(OverlayWriteOutcome::Stale);
    }

    match write_render_buf(render_buf) {
        Ok(()) => {
            h.commit_overlay_write(ticket);
            // Otherwise this took the popup down.
            if h.is_visible() {
                latency::rendered(render_buf.len());
            }
            drop(h);
            Ok(OverlayWriteOutcome::Written)
        }
        Err(e) => {
            drop(h);
            tracing::debug!("overlay stdout write/flush failed: {e}");
            Err(e)
        }
    }
}

/// Debounce loop: waits for buffer-change notifications, resets a timer on each
/// new notification, and fires suggestions once the timer expires (typing pause).
async fn debounce_loop(
    notify: Arc<Notify>,
    handler: Arc<Mutex<InputHandler>>,
    parser: Arc<Mutex<TerminalParser>>,
    delay_ms: u64,
) {
    let delay = std::time::Duration::from_millis(delay_ms);
    loop {
        // Wait for first buffer change notification
        notify.notified().await;

        // Debounce: reset timer on every new notification
        loop {
            tokio::select! {
                _ = notify.notified() => { continue; }
                _ = tokio::time::sleep(delay) => { break; }
            }
        }

        // Timer expired — fire trigger with bounded-block support.
        //
        // Phase 1: run suggest_sync under the handler lock and paint sync-only
        // results. If a high-priority async generator is pending and
        // render_block_ms > 0, we get back a `NeedsBlock` variant carrying
        // the channel receiver and sync geometry.
        let mut render_buf = Vec::new();
        let (prepared, render_ticket) = {
            let mut h = match handler.lock() {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("debounce skipped (handler lock poisoned): {e}");
                    return;
                }
            };
            crash::test_panic("debounce");
            if h.is_debounce_suppressed() || !h.auto_trigger_enabled() {
                continue;
            }
            let prepared = h.prepare_trigger_with_block(&parser, &mut render_buf);
            h.update_ghost_text(&parser, &mut render_buf);
            (prepared, h.overlay_write_ticket())
        };
        if !render_buf.is_empty() {
            if let Err(e) = write_overlay_if_current(&handler, render_ticket, &render_buf) {
                tracing::debug!("debounce overlay write/flush failed: {e}");
                break;
            }
        }

        // Phase 2 (only when blocking): await the generator outside the lock,
        // then re-acquire the lock to merge and repaint.
        if let TriggerPrepared::NeedsBlock {
            mut rx,
            sync_suggestions,
            block_ms,
            cursor_row,
            cursor_col,
            screen_rows,
            screen_cols,
            fingerprint,
            current_word,
        } = prepared
        {
            let timeout_dur = Duration::from_millis(block_ms);
            // Three-way race:
            // 1. Generator completes within the block window → merge + single paint.
            // 2. Timeout fires → restore rx, paint sync-only, dynamic_merge_loop
            //    delivers result when generator finishes later.
            // 3. New keystroke arrives (debounce notify) → abort the wait entirely.
            //    The outer debounce loop will re-fire trigger for the new buffer
            //    and overwrite `dynamic_rx` anyway, so we simply drop rx here.
            let (maybe_async, rx_after_recv, rx_on_timeout) = tokio::select! {
                maybe_result = rx.recv() => {
                    // Generator completed within the window (or sent empty).
                    (maybe_result, Some(rx), None)
                }
                _ = tokio::time::sleep(timeout_dur) => {
                    // Timeout: restore rx so dynamic_merge_loop can merge later.
                    (None, None, Some(rx))
                }
                _ = notify.notified() => {
                    // Keystroke supersedes. Abort the orphaned generator
                    // task (its results would land in a None rx and be
                    // silently discarded), then re-arm the notify so the
                    // outer loop re-fires immediately against the fresh
                    // buffer instead of waiting for the next keystroke.
                    drop(rx);
                    match handler.lock() {
                        Ok(mut h) => h.abort_dynamic_task_and_clear_ctx(),
                        Err(e) => tracing::warn!(
                            "handler mutex poisoned during keystroke-cancel cleanup: {e}"
                        ),
                    }
                    notify.notify_one();
                    continue;
                }
            };

            let mut render_buf2 = Vec::new();
            let render_ticket2 = {
                let mut h = match handler.lock() {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!(
                            "debounce apply_block_result skipped (handler lock poisoned): {e}"
                        );
                        return;
                    }
                };
                h.apply_block_result(
                    &parser,
                    &mut render_buf2,
                    maybe_async,
                    rx_after_recv,
                    rx_on_timeout,
                    sync_suggestions,
                    cursor_row,
                    cursor_col,
                    screen_rows,
                    screen_cols,
                    fingerprint,
                    &current_word,
                );
                h.update_ghost_text(&parser, &mut render_buf2);
                h.overlay_write_ticket()
            };
            if !render_buf2.is_empty() {
                if let Err(e) = write_overlay_if_current(&handler, render_ticket2, &render_buf2) {
                    tracing::debug!("debounce overlay write/flush failed: {e}");
                    break;
                }
            }
        }
    }
}

/// Dynamic merge loop: awaits notification from script generator tasks and
/// merges results into the popup. This ensures dynamic results render even
/// when the shell is idle (no PTY output flowing through Task B).
async fn dynamic_merge_loop(
    notify: Arc<Notify>,
    handler: Arc<Mutex<InputHandler>>,
    parser: Arc<Mutex<TerminalParser>>,
) {
    loop {
        notify.notified().await;
        let mut render_buf = Vec::new();
        let render_ticket = {
            let mut h = match handler.lock() {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("dynamic merge skipped (handler lock poisoned): {e}");
                    continue;
                }
            };
            h.try_merge_dynamic(&parser, &mut render_buf);
            h.update_ghost_text(&parser, &mut render_buf);
            h.overlay_write_ticket()
        };
        if !render_buf.is_empty() {
            if let Err(e) = write_overlay_if_current(&handler, render_ticket, &render_buf) {
                tracing::debug!("dynamic merge overlay write/flush failed: {e}");
                break;
            }
        }
    }
}

/// Background loop that wakes when the detail-box debounce window expires
/// and re-renders the popup so the box catches up to the settled selection.
///
/// Mirrors `dynamic_merge_loop`/`feedback_tick_loop`: notify-driven, locks
/// the handler briefly to render into a buffer, then writes through the
/// overlay-ownership ticket so a stale render is dropped instead of
/// overwriting fresh output.
async fn detail_redraw_loop(
    notify: Arc<Notify>,
    handler: Arc<Mutex<InputHandler>>,
    parser: Arc<Mutex<TerminalParser>>,
) {
    loop {
        notify.notified().await;
        if let Err(e) = detail_redraw_iteration(&handler, &parser, |buf| {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(buf).and_then(|()| stdout.flush())
        }) {
            tracing::debug!("detail redraw overlay write/flush failed: {e}");
            break;
        }
    }
}

fn detail_redraw_iteration(
    handler: &Arc<Mutex<InputHandler>>,
    parser: &Arc<Mutex<TerminalParser>>,
    write_render_buf: impl FnOnce(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<OverlayWriteOutcome> {
    let mut buf: Vec<u8> = Vec::new();
    let render_ticket = {
        let mut h = match handler.lock() {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("detail redraw skipped (handler lock poisoned): {e}");
                return Ok(OverlayWriteOutcome::Empty);
            }
        };
        h.clear_detail_debounce_pending();
        // Only re-render when a popup is actually visible. The notify could
        // fire for a debounce timer that started on a now-dismissed popup;
        // render_for_detail_redraw is a no-op in that case.
        h.render_for_detail_redraw(parser, &mut buf);
        h.overlay_write_ticket()
    };
    write_overlay_if_current_using(handler, render_ticket, &buf, write_render_buf)
}

#[cfg(test)]
fn detail_redraw_iteration_to_writer(
    handler: &Arc<Mutex<InputHandler>>,
    parser: &Arc<Mutex<TerminalParser>>,
    writer: &mut dyn Write,
) -> std::io::Result<OverlayWriteOutcome> {
    detail_redraw_iteration(handler, parser, |buf| {
        writer.write_all(buf).and_then(|()| writer.flush())
    })
}

async fn feedback_tick_loop(notify: Arc<Notify>, handler: Arc<Mutex<InputHandler>>) {
    loop {
        notify.notified().await;
        let mut next_ms: u64 = 0;
        loop {
            if next_ms > 0 {
                tokio::time::sleep(Duration::from_millis(next_ms)).await;
            }
            let mut render_buf: Vec<u8> = Vec::new();
            let (keep_running, render_ticket) = {
                let mut h = match handler.lock() {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!("feedback tick skipped (handler lock poisoned): {e}");
                        break;
                    }
                };
                let keep_running = if h.feedback_kind().is_loading() {
                    h.render_indicator_only(&mut render_buf);
                    next_ms = 80;
                    true
                } else if h.clear_expired_feedback(&mut render_buf) {
                    next_ms = 200;
                    false
                } else {
                    next_ms = 200;
                    h.feedback_kind().since().is_some()
                };
                (keep_running, h.overlay_write_ticket())
            };
            if !render_buf.is_empty() {
                match write_overlay_if_current(&handler, render_ticket, &render_buf) {
                    Ok(OverlayWriteOutcome::Written | OverlayWriteOutcome::Empty) => {}
                    Ok(OverlayWriteOutcome::Stale) => break,
                    Err(e) => {
                        tracing::debug!("feedback overlay write/flush failed: {e}");
                        break;
                    }
                }
            }
            if !keep_running {
                break;
            }
        }
    }
}

/// Returns true if ghost-complete should replace itself with a plain shell
/// because multi-terminal support is disabled and we're not on Ghostty.
pub fn should_fallback_to_shell(
    terminal: &gc_terminal::Terminal,
    multi_terminal_enabled: bool,
) -> bool {
    // All known terminals work without the experimental flag.
    // Only Unknown terminals require multi_terminal = true.
    matches!(terminal, gc_terminal::Terminal::Unknown(_)) && !multi_terminal_enabled
}

/// Outcome of dispatching a CPR response back through the proxy. Pure
/// transformation over `TerminalState` — extracted from Task A so the
/// FIFO ordering invariant can be unit-tested without spawning the
/// full proxy. Both `ForwardToPty` and `DropEmpty` carry the
/// coordinates so the caller can re-encode and write to the PTY; the
/// only difference is whether the empty-queue case warrants a warn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CprAction {
    SyncOurs(u16, u16),
    ForwardToPty(u16, u16),
    DropEmpty(u16, u16),
}

fn dispatch_cpr_response(state: &mut gc_parser::TerminalState, row: u16, col: u16) -> CprAction {
    match state.claim_next_cpr() {
        Some(CprOwner::Ours) => CprAction::SyncOurs(row, col),
        Some(CprOwner::Shell) => CprAction::ForwardToPty(row, col),
        None => CprAction::DropEmpty(row, col),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gc_config::DescriptionBoxMode;
    use gc_suggest::{Suggestion, SuggestionKind, SuggestionSource};
    use gc_terminal::Terminal;

    #[test]
    fn test_known_terminals_never_fall_back() {
        // All known terminals work without the experimental flag
        let known = [
            Terminal::Ghostty,
            // Otty (Ghostty fork) must work without multi_terminal — it is a
            // known terminal, so it never falls back to a plain shell.
            Terminal::Otty,
            Terminal::Kitty,
            Terminal::WezTerm,
            Terminal::Alacritty,
            Terminal::Rio,
            Terminal::ITerm2,
            Terminal::TerminalApp,
        ];
        for terminal in &known {
            assert!(
                !should_fallback_to_shell(terminal, false),
                "{terminal} should not fall back without multi_terminal flag"
            );
            assert!(
                !should_fallback_to_shell(terminal, true),
                "{terminal} should not fall back with multi_terminal flag"
            );
        }
    }

    #[test]
    fn test_unknown_falls_back_without_flag() {
        assert!(should_fallback_to_shell(
            &Terminal::Unknown("foot".into()),
            false
        ));
    }

    #[test]
    fn test_unknown_runs_with_flag() {
        assert!(!should_fallback_to_shell(
            &Terminal::Unknown("foot".into()),
            true
        ));
    }

    #[test]
    fn private_osc_filter_strips_shell_env_frames() {
        let mut filter = PrivateOscFilter::default();

        let out = filter.filter(b"before\x1b]7773;AWS_PROFILE%3Ddev%00SECRET%3Dx\x07after");

        assert_eq!(out, b"beforeafter");
    }

    #[test]
    fn private_osc_filter_preserves_other_osc_frames() {
        let mut filter = PrivateOscFilter::default();

        // OSC 7 (CWD) is non-private and must pass through unchanged.
        let input = b"before\x1b]7;file:///tmp/work\x07after";
        let out = filter.filter(input);

        assert_eq!(out, input);
    }

    #[test]
    fn private_osc_filter_strips_shell_env_frames_across_chunks() {
        let mut filter = PrivateOscFilter::default();

        let first = filter.filter(b"before\x1b]777");
        let second = filter.filter(b"3;AWS_PROFILE%3Ddev");
        let third = filter.filter(b"%00SECRET%3Dx\x07after");

        assert_eq!(first, b"before");
        assert!(second.is_empty());
        assert_eq!(third, b"after");
    }

    #[test]
    fn private_osc_filter_strips_osc_7770() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7770;git checkout\x07hello";
        assert_eq!(f.filter(input), b"hello");
    }

    #[test]
    fn private_osc_filter_strips_osc_7771() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7771;A\x07prompt";
        assert_eq!(f.filter(input), b"prompt");
    }

    #[test]
    fn private_osc_filter_strips_osc_7772() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7772;0;buffer\x07tail";
        assert_eq!(f.filter(input), b"tail");
    }

    #[test]
    fn private_osc_filter_still_strips_osc_7773() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7773;PATH%3D%2Fbin%00\x07rest";
        assert_eq!(f.filter(input), b"rest");
    }

    #[test]
    fn private_osc_filter_strips_osc_7774_env_truncated() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7774;env_truncated;65536\x07tail";
        assert_eq!(f.filter(input), b"tail");
    }

    #[test]
    fn private_osc_filter_strips_osc_7774_zle_hook_disabled() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7774;zle_hook_disabled;completion%3Afoo\x07tail";
        assert_eq!(f.filter(input), b"tail");
    }

    #[test]
    fn private_osc_filter_preserves_osc_7_cwd() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7;file:///tmp\x07tail";
        // Non-GC-private OSC must pass through.
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_preserves_osc_133() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]133;A\x07tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_preserves_osc_633_vscode() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]633;A\x07tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_strips_st_terminated_private_frame_without_semicolon() {
        // Regression: vte parses `\x1b]7773\x1b\\` as a complete OSC 7773
        // terminated by ST with no `;`. The filter must strip it entirely
        // rather than leaking the `\x1b]7773` prefix to the terminal.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7773\x1b\\rest";
        assert_eq!(f.filter(input), b"rest");
    }

    #[test]
    fn private_osc_filter_strips_st_terminated_private_frame_across_chunks() {
        let mut f = PrivateOscFilter::default();
        let first = f.filter(b"\x1b]7773;da");
        let second = f.filter(b"ta\x1b\\rest");
        assert!(first.is_empty());
        assert_eq!(second, b"rest");
    }

    #[test]
    fn private_osc_filter_preserves_osc8_hyperlink_with_multiple_semicolons() {
        // OSC 8 hyperlinks carry multiple `;` in the payload; a non-private
        // code must pass through unchanged regardless of payload structure.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]8;;https://example.com\x07tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_preserves_osc_code_that_is_prefix_of_private_code() {
        // `777` is a prefix of `7770`-`7774` but is not itself private.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]777;x\x07tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_preserves_st_terminated_non_private_frame() {
        // Regression: the `byte == 0x1b` branch in `CodeAcc` must flush the
        // prefix and re-enter `Esc` (not `StripEsc`) when `acc` is not a
        // private code. A regression that always entered `StripEsc` here
        // would silently swallow legitimate OSC 133 ST-terminated frames.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]133\x1b\\tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_passes_long_six_digit_osc_through_unchanged() {
        // Pin that long OSC codes pass through unchanged so a 6+ digit input
        // is never silently consumed — the filter must only intercept the
        // known private 4-digit `777x` band.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]123456;x\x07tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn buffer_dirty_action_triggers_immediately_when_delay_zero_and_display_caught_up() {
        // OSC + redraw landed in same batch → buffer_pending_display=false
        assert_eq!(
            buffer_dirty_action(false, 0, true, false, false),
            BufferDirtyAction::Immediate(Action::Trigger)
        );
    }

    #[test]
    fn buffer_dirty_action_defers_when_delay_zero_and_display_pending() {
        // OSC arrived alone, redraw hasn't been processed yet
        assert_eq!(
            buffer_dirty_action(false, 0, true, false, true),
            BufferDirtyAction::Defer(Action::Trigger)
        );
    }

    #[test]
    fn buffer_dirty_action_ignores_when_auto_trigger_disabled() {
        // Exhaustive over has_pending_trigger × buffer_pending_display × delay_ms.
        // auto_disabled must dominate every combination — guards against a
        // future refactor that hoists has_pending_trigger above the
        // auto-disabled check.
        for has_pending in [false, true] {
            for pending in [false, true] {
                for delay_ms in [0u64, 150] {
                    for suppressed in [false, true] {
                        assert_eq!(
                            buffer_dirty_action(has_pending, delay_ms, false, suppressed, pending),
                            BufferDirtyAction::Ignore,
                            "auto-disabled must dominate (has_pending={has_pending}, \
                             delay_ms={delay_ms}, suppressed={suppressed}, \
                             pending_display={pending})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn buffer_dirty_action_ignores_when_debounce_suppressed_and_no_pending_trigger() {
        // Exhaustive over delay_ms × buffer_pending_display. The early
        // `if debounce_suppressed { return Ignore }` returns regardless of
        // delay_ms; iterating both cells guards against a future refactor that
        // hoists the delay_ms != 0 branch above the suppression check and
        // silently flips delay_ms=150 to Defer/Immediate(Debounce).
        for delay_ms in [0u64, 150] {
            for pending in [false, true] {
                assert_eq!(
                    buffer_dirty_action(false, delay_ms, true, true, pending),
                    BufferDirtyAction::Ignore,
                    "suppressed must dominate (delay_ms={delay_ms}, pending_display={pending})"
                );
            }
        }
    }

    #[test]
    fn buffer_dirty_action_debounces_when_delay_positive_and_display_caught_up() {
        assert_eq!(
            buffer_dirty_action(false, 150, true, false, false),
            BufferDirtyAction::Immediate(Action::Debounce)
        );
    }

    #[test]
    fn buffer_dirty_action_defers_to_debounce_when_delay_positive_and_display_pending() {
        assert_eq!(
            buffer_dirty_action(false, 150, true, false, true),
            BufferDirtyAction::Defer(Action::Debounce)
        );
    }

    #[test]
    fn buffer_dirty_action_prefers_pending_trigger_when_display_caught_up() {
        // Pending trigger from input handler bypasses debounce_suppressed
        assert_eq!(
            buffer_dirty_action(true, 150, true, true, false),
            BufferDirtyAction::Immediate(Action::Trigger)
        );
    }

    #[test]
    fn buffer_dirty_action_defers_pending_trigger_when_display_pending() {
        // Pending trigger but redraw hasn't applied yet — must defer to avoid stale cursor.
        assert_eq!(
            buffer_dirty_action(true, 150, true, true, true),
            BufferDirtyAction::Defer(Action::Trigger)
        );
    }

    #[test]
    fn pending_trigger_resolve_returns_none_when_empty() {
        let mut pending = PendingTrigger::new();
        assert_eq!(pending.resolve(true, false), None);
        assert!(!pending.is_pending());
    }

    #[test]
    fn pending_trigger_resolve_clears_slot_on_resolution() {
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Trigger);
        let resolved = pending.resolve(true, false);
        assert_eq!(resolved, Some(Action::Trigger));
        assert!(
            !pending.is_pending(),
            "slot must be cleared so a stale entry cannot fire later"
        );
    }

    #[test]
    fn pending_trigger_resolve_drops_when_auto_trigger_disabled() {
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Trigger);
        assert_eq!(pending.resolve(false, false), None);
        assert!(
            !pending.is_pending(),
            "disabled auto-trigger must drain the slot, not leave it for a later batch"
        );
    }

    #[test]
    fn pending_trigger_resolve_drops_debounce_when_auto_trigger_disabled() {
        // Pins that the auto_trigger check gates Debounce too — guards against
        // a refactor that moves the auto_trigger_enabled check inside the
        // match arms and silently lets stashed Debounce fire.
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Debounce);
        assert_eq!(pending.resolve(false, false), None);
        assert!(!pending.is_pending());
    }

    #[test]
    fn pending_trigger_resolve_skips_debounce_when_suppressed() {
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Debounce);
        assert_eq!(pending.resolve(true, true), None);
        assert!(!pending.is_pending());
    }

    #[test]
    fn pending_trigger_resolve_keeps_immediate_trigger_under_debounce_suppression() {
        // Action::Trigger was stashed by has_pending_trigger or delay_ms=0.
        // Both bypass debounce_suppressed, so the resolve path must too.
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Trigger);
        assert_eq!(pending.resolve(true, true), Some(Action::Trigger));
        assert!(!pending.is_pending());
    }

    #[test]
    fn pending_trigger_stash_supersedes_prior_entry() {
        // A stale defer must never out-survive a fresh one — the second buffer
        // event reflects newer cursor geometry.
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Trigger);
        assert!(pending.is_pending());
        pending.stash(Action::Debounce);
        assert_eq!(
            pending.resolve(true, false),
            Some(Action::Debounce),
            "newer Defer must overwrite the prior stash, not merge or be discarded"
        );
    }

    /// Exercise the dispatcher's `pending_trigger` reset wiring: the stdout
    /// task clears the slot on every non-Defer arm so a stashed entry from a
    /// prior iteration cannot survive a newer Trigger/Debounce/Ignore and
    /// fire spuriously when display catches up later.
    fn apply_buffer_dirty_action(slot: &mut PendingTrigger, action: BufferDirtyAction) {
        match action {
            BufferDirtyAction::Immediate(_) => slot.clear_for_supersede("immediate"),
            BufferDirtyAction::Defer(a) => slot.stash(a),
            BufferDirtyAction::Ignore => slot.clear_for_supersede("ignore"),
        }
    }

    #[test]
    fn pending_trigger_cleared_by_immediate_trigger() {
        let mut slot = PendingTrigger::new();
        slot.stash(Action::Trigger);
        apply_buffer_dirty_action(&mut slot, BufferDirtyAction::Immediate(Action::Trigger));
        assert!(
            !slot.is_pending(),
            "immediate Trigger must drain prior stash"
        );
    }

    #[test]
    fn pending_trigger_cleared_by_immediate_debounce() {
        let mut slot = PendingTrigger::new();
        slot.stash(Action::Trigger);
        apply_buffer_dirty_action(&mut slot, BufferDirtyAction::Immediate(Action::Debounce));
        assert!(
            !slot.is_pending(),
            "immediate Debounce must drain prior Trigger stash even though it demotes the user intent"
        );
    }

    #[test]
    fn pending_trigger_cleared_by_ignore() {
        let mut slot = PendingTrigger::new();
        slot.stash(Action::Trigger);
        apply_buffer_dirty_action(&mut slot, BufferDirtyAction::Ignore);
        assert!(!slot.is_pending(), "Ignore must drain prior stash");
    }

    #[test]
    fn pending_trigger_overwritten_by_defer() {
        let mut slot = PendingTrigger::new();
        slot.stash(Action::Trigger);
        apply_buffer_dirty_action(&mut slot, BufferDirtyAction::Defer(Action::Debounce));
        assert!(
            slot.is_pending(),
            "Defer must keep slot populated (with overwritten action)"
        );
        assert_eq!(slot.resolve(true, false), Some(Action::Debounce));
    }

    #[test]
    fn resolved_defer_debounce_drives_notify_one() {
        // Mirrors the stdout-task wiring: PendingTrigger::resolve →
        // Some(Debounce) → debounce_notify.notify_one(). A waiter parked on
        // .notified() must complete after that single notify_one.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        rt.block_on(async {
            let notify = Arc::new(Notify::new());
            let mut pending = PendingTrigger::new();
            pending.stash(Action::Debounce);
            let resolved = pending.resolve(true, false);
            assert_eq!(resolved, Some(Action::Debounce));
            if let Some(Action::Debounce) = resolved {
                notify.notify_one();
            }
            tokio::time::timeout(std::time::Duration::from_millis(100), notify.notified())
                .await
                .expect("notify_one must wake a parked waiter");
        });
    }

    use gc_parser::TerminalParser;

    fn make_state(rows: u16, cols: u16) -> TerminalParser {
        TerminalParser::new(rows, cols)
    }

    fn parser_with_buffer(buffer: &str) -> Arc<Mutex<TerminalParser>> {
        parser_with_buffer_and_size(buffer, 24, 80)
    }

    fn parser_with_buffer_and_size(
        buffer: &str,
        rows: u16,
        cols: u16,
    ) -> Arc<Mutex<TerminalParser>> {
        let parser = Arc::new(Mutex::new(TerminalParser::new(rows, cols)));
        let cursor = buffer.chars().count();
        let osc = format!("\x1b]7770;{cursor};{buffer}\x07");
        parser.lock().unwrap().process_bytes(osc.as_bytes());
        parser
    }

    fn detail_suggestion(text: &str, description: &str) -> Suggestion {
        Suggestion {
            text: text.to_string(),
            description: Some(description.to_string()),
            kind: SuggestionKind::Command,
            source: SuggestionSource::Spec,
            ..Default::default()
        }
    }

    fn write_custom_only_spec(dir: &std::path::Path) {
        std::fs::write(
            dir.join("custom-only.json"),
            r#"{"name":"custom-only","subcommands":[{"name":"local"}]}"#,
        )
        .unwrap();
    }

    fn proxy_resolution_test_handler(resolution: &SpecDirResolution) -> InputHandler {
        input_handler_for_resolution(resolution, TerminalProfile::for_ghostty())
            .expect("handler")
            .with_suggest_config(20, false, 0, false, true, false, false, 100)
    }

    fn trigger_texts(handler: &mut InputHandler, buffer: &str) -> Vec<String> {
        let parser = parser_with_buffer(buffer);
        let mut stdout = Vec::new();
        handler.trigger(&parser, &mut stdout);
        handler
            .current_suggestions()
            .iter()
            .map(|suggestion| suggestion.text.clone())
            .collect()
    }

    #[test]
    fn input_handler_resolution_includes_embedded_specs_when_requested() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let specs_dir = tempfile::TempDir::new().unwrap();
        write_custom_only_spec(specs_dir.path());
        let resolution = SpecDirResolution {
            dirs: vec![specs_dir.path().to_path_buf()],
            include_embedded: true,
        };
        let mut handler = proxy_resolution_test_handler(&resolution);

        let texts = trigger_texts(&mut handler, "git ");

        assert!(
            texts.iter().any(|text| text == "checkout"),
            "embedded git subcommands should be available with include_embedded=true: {texts:?}"
        );
    }

    #[test]
    fn input_handler_resolution_excludes_embedded_specs_when_not_requested() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let specs_dir = tempfile::TempDir::new().unwrap();
        write_custom_only_spec(specs_dir.path());
        let resolution = SpecDirResolution {
            dirs: vec![specs_dir.path().to_path_buf()],
            include_embedded: false,
        };
        let mut handler = proxy_resolution_test_handler(&resolution);

        let texts = trigger_texts(&mut handler, "git ");

        assert!(
            !texts.iter().any(|text| text == "checkout"),
            "embedded git subcommands should not be available with include_embedded=false: {texts:?}"
        );
    }

    #[test]
    fn dispatch_with_ours_at_head_syncs() {
        let mut p = make_state(24, 80);
        p.state_mut().enqueue_cpr(CprOwner::Ours);
        let action = dispatch_cpr_response(p.state_mut(), 5, 10);
        assert_eq!(action, CprAction::SyncOurs(5, 10));
    }

    #[test]
    fn dispatch_with_shell_at_head_forwards() {
        let mut p = make_state(24, 80);
        p.state_mut().enqueue_cpr(CprOwner::Shell);
        let action = dispatch_cpr_response(p.state_mut(), 3, 7);
        assert_eq!(action, CprAction::ForwardToPty(3, 7));
    }

    #[test]
    fn dispatch_with_empty_queue_returns_drop() {
        let mut p = make_state(24, 80);
        let action = dispatch_cpr_response(p.state_mut(), 1, 1);
        assert_eq!(action, CprAction::DropEmpty(1, 1));
    }

    #[test]
    fn deferred_sync_reschedules_when_shell_cpr_in_flight() {
        // Push Shell first (e.g., the shell sent CSI 6n), then Ours (proxy
        // queued its own request next). Responses must dispatch in that
        // same send-order — never the reverse. This is the bug class the
        // FIFO ordering fixes.
        let mut p = make_state(24, 80);
        p.state_mut().enqueue_cpr(CprOwner::Shell);
        p.state_mut().enqueue_cpr(CprOwner::Ours);
        assert_eq!(
            dispatch_cpr_response(p.state_mut(), 1, 1),
            CprAction::ForwardToPty(1, 1)
        );
        assert_eq!(
            dispatch_cpr_response(p.state_mut(), 2, 2),
            CprAction::SyncOurs(2, 2)
        );
    }

    #[test]
    fn shell_cpr_arrives_while_our_cpr_pending() {
        // Reverse order: proxy queued Ours first, then a shell program
        // sent CSI 6n. Responses must dispatch in that same order.
        let mut p = make_state(24, 80);
        p.state_mut().enqueue_cpr(CprOwner::Ours);
        p.state_mut().enqueue_cpr(CprOwner::Shell);
        assert_eq!(
            dispatch_cpr_response(p.state_mut(), 4, 4),
            CprAction::SyncOurs(4, 4)
        );
        assert_eq!(
            dispatch_cpr_response(p.state_mut(), 5, 5),
            CprAction::ForwardToPty(5, 5)
        );
    }

    #[test]
    fn rollback_ours_after_shell_preserves_shell_dispatch() {
        // Task B enqueues Ours on top of an already-pending Shell entry,
        // then the stdout write fails before `CSI 6n` reached the terminal.
        // Rolling back the Ours token must leave the queue with just the
        // Shell entry, and the next CPR response must still dispatch to
        // ForwardToPty with no Ours residue.
        let mut p = make_state(24, 80);
        p.state_mut().enqueue_cpr(CprOwner::Shell);
        let ours = p.state_mut().enqueue_cpr(CprOwner::Ours);
        assert!(p.state_mut().rollback_cpr(ours));
        assert_eq!(p.state().cpr_queue_len(), 1);
        assert_eq!(
            dispatch_cpr_response(p.state_mut(), 7, 3),
            CprAction::ForwardToPty(7, 3)
        );
        assert_eq!(p.state().cpr_queue_len(), 0);
    }

    #[test]
    fn nothing_is_drawn_once_the_handler_is_retired() {
        let handler = Arc::new(Mutex::new(
            InputHandler::new(&[], gc_terminal::TerminalProfile::for_ghostty()).expect("handler"),
        ));
        handler.lock().unwrap().retire();
        // A task that hadn't noticed yet, rendering after the switch.
        let ticket = handler.lock().unwrap().overlay_write_ticket();
        let outcome = write_overlay_if_current_using(&handler, ticket, b"popup", |_| {
            panic!("must not write")
        });
        assert_eq!(outcome.unwrap(), OverlayWriteOutcome::Stale);
    }

    #[test]
    fn a_poisoned_handler_lock_does_not_look_like_a_lost_terminal() {
        let handler = Arc::new(Mutex::new(
            InputHandler::new(&[], gc_terminal::TerminalProfile::for_ghostty()).expect("handler"),
        ));
        let ticket = handler.lock().unwrap().overlay_write_ticket();
        let poisoner = Arc::clone(&handler);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(handler.is_poisoned());
        let outcome = write_overlay_if_current(&handler, ticket, b"popup");
        assert_eq!(outcome.unwrap(), OverlayWriteOutcome::Stale);
    }

    /// Collects what the shell would receive.
    #[derive(Clone, Default)]
    struct ShellInput(Arc<Mutex<Vec<u8>>>);

    impl Write for ShellInput {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn passthrough_forwards_input_but_swallows_the_answer_to_our_cpr() {
        let handler = Arc::new(Mutex::new(
            InputHandler::new(&[], gc_terminal::TerminalProfile::for_ghostty()).expect("handler"),
        ));
        let parser = Arc::new(Mutex::new(make_state(24, 80)));
        parser
            .lock()
            .unwrap()
            .state_mut()
            .enqueue_cpr(CprOwner::Ours);
        let passthrough = Arc::new(Passthrough::new(Arc::clone(&handler)));
        let shell = ShellInput::default();
        let mut input = InputRelay {
            pty_writer: Box::new(shell.clone()),
            key_parser: KeyParser::new(),
            keys: VecDeque::new(),
            read_at: Instant::now(),
            parser,
            handler,
            passthrough: Arc::clone(&passthrough),
        };
        // The answer is cut in two by the read that precedes the crash.
        assert!(input.relay(b"a\x1b[5").is_ok());
        passthrough.engage("test");
        assert!(input.relay(b";7Rb").is_ok());
        assert_eq!(*shell.0.lock().unwrap(), b"ab");

        // With none due, bytes go through as they come, reports included.
        assert!(input.relay(b"\x1b[5;7R\x1b[1;5").is_ok());
        assert!(input.relay(b"C\xc3").is_ok());
        assert_eq!(*shell.0.lock().unwrap(), b"ab\x1b[5;7R\x1b[1;5C\xc3");
    }

    #[test]
    fn write_overlay_if_current_drops_stale_overlay_after_epoch_bump() {
        let handler = Arc::new(Mutex::new(
            InputHandler::new(&[], gc_terminal::TerminalProfile::for_ghostty()).expect("handler"),
        ));
        let stale_ticket = handler.lock().expect("handler").overlay_write_ticket();

        {
            let mut h = handler.lock().expect("handler");
            h.handle_terminal_output(&mut Vec::new(), false, 1);
            assert_ne!(h.output_epoch(), stale_ticket.epoch);
        }

        let outcome = write_overlay_if_current(&handler, stale_ticket, b"stale overlay bytes")
            .expect("stale overlay should not be an I/O error");

        assert_eq!(outcome, OverlayWriteOutcome::Stale);
    }

    // The trigger() / handle_terminal_output() paths spawn a tokio task
    // for async generator dispatch when the engine resolves a known
    // command. Now that SuggestionEngine::new loads the embedded corpus
    // (so `git ` resolves), these tests need a runtime in scope to host
    // the spawn. The previous SpecStore::load_from_dirs(&[]) flow
    // produced an empty store, so dispatch never fired and a runtime
    // was unnecessary.
    #[test]
    fn write_overlay_if_current_discards_owned_state_on_stale_write() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let handler = Arc::new(Mutex::new(
            InputHandler::new(&[], gc_terminal::TerminalProfile::for_ghostty()).expect("handler"),
        ));
        let parser = parser_with_buffer("git ");
        let (stale_ticket, stale_buf) = {
            let mut h = handler.lock().expect("handler");
            let mut render_buf = Vec::new();
            h.trigger(&parser, &mut render_buf);
            assert!(!render_buf.is_empty(), "setup: trigger should render popup");
            (h.overlay_write_ticket(), render_buf)
        };

        {
            let mut h = handler.lock().expect("handler");
            h.handle_terminal_output(&mut Vec::new(), false, 1);
            assert_ne!(h.output_epoch(), stale_ticket.epoch);
        }

        let outcome = write_overlay_if_current(&handler, stale_ticket, &stale_buf)
            .expect("stale overlay should not be an I/O error");

        assert_eq!(outcome, OverlayWriteOutcome::Stale);
        assert!(
            !handler.lock().expect("handler").has_overlay_ownership(),
            "handler must not keep ownership for overlay bytes that never reached stdout"
        );
    }

    #[test]
    fn write_overlay_if_current_preserves_newer_overlay_after_stale_render_race() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let handler = Arc::new(Mutex::new(
            InputHandler::new(&[], gc_terminal::TerminalProfile::for_ghostty()).expect("handler"),
        ));
        let parser = parser_with_buffer("git ");
        let (stale_ticket, stale_buf) = {
            let mut h = handler.lock().expect("handler");
            let mut render_buf = Vec::new();
            h.trigger(&parser, &mut render_buf);
            assert!(
                !render_buf.is_empty(),
                "setup: first render should produce bytes"
            );
            (h.overlay_write_ticket(), render_buf)
        };

        {
            let mut h = handler.lock().expect("handler");
            let mut newer_buf = Vec::new();
            h.process_key(&KeyEvent::ArrowDown, &parser, &mut newer_buf);
            assert!(
                !newer_buf.is_empty(),
                "setup: newer repaint should produce bytes"
            );
            assert_ne!(h.output_epoch(), stale_ticket.epoch);
            assert!(
                h.has_overlay_ownership(),
                "setup: newer overlay ownership should still be current"
            );
        }

        let outcome = write_overlay_if_current(&handler, stale_ticket, &stale_buf)
            .expect("stale overlay should not be an I/O error");

        assert_eq!(outcome, OverlayWriteOutcome::Stale);
        assert!(
            handler.lock().expect("handler").has_overlay_ownership(),
            "dropping an older stale render must not clear newer overlay ownership"
        );
    }

    #[test]
    fn write_overlay_if_current_lets_shell_cleanup_supersede_stale_teardown_cleanup() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let handler = Arc::new(Mutex::new(
            InputHandler::new(&[], gc_terminal::TerminalProfile::for_ghostty()).expect("handler"),
        ));
        let parser = parser_with_buffer("git ");

        {
            let mut h = handler.lock().expect("handler");
            let mut initial_buf = Vec::new();
            h.trigger(&parser, &mut initial_buf);
            assert!(
                !initial_buf.is_empty(),
                "setup: trigger should render popup"
            );
            let initial_ticket = h.overlay_write_ticket();
            h.commit_overlay_write(initial_ticket);
            assert!(
                h.has_overlay_ownership(),
                "setup: committed popup should own a layout"
            );
        }

        let (cleanup_ticket, cleanup_buf) = {
            let mut h = handler.lock().expect("handler");
            let mut cleanup_buf = Vec::new();
            let forward = h.process_key(&KeyEvent::Printable('x'), &parser, &mut cleanup_buf);
            assert_eq!(forward, b"x");
            assert!(
                !cleanup_buf.is_empty(),
                "setup: typing into a visible popup should stage cleanup bytes"
            );
            assert!(
                h.has_overlay_ownership(),
                "staged teardown cleanup must keep layout ownership until the cleanup is written"
            );
            (h.overlay_write_ticket(), cleanup_buf)
        };

        {
            let mut h = handler.lock().expect("handler");
            let mut shell_cleanup = Vec::new();
            h.handle_terminal_output(&mut shell_cleanup, true, 0);
            assert!(
                !shell_cleanup.is_empty(),
                "shell output racing the pending teardown must clear the still-owned layout"
            );
            assert_ne!(h.output_epoch(), cleanup_ticket.epoch);
        }

        let outcome = write_overlay_if_current(&handler, cleanup_ticket, &cleanup_buf)
            .expect("stale cleanup should not be an I/O error");

        assert_eq!(outcome, OverlayWriteOutcome::Stale);
        assert!(
            !handler.lock().expect("handler").has_overlay_ownership(),
            "shell-output cleanup should have superseded the stale teardown cleanup"
        );
    }

    #[tokio::test]
    async fn detail_redraw_iteration_clears_pending_and_commits_settled_detail() {
        let handler = InputHandler::new_with_embedded(
            &[std::path::PathBuf::from(".")],
            TerminalProfile::for_ghostty(),
            false,
        )
        .expect("handler")
        .with_popup_widths(20, 40)
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 5)
        .test_with_visible_suggestions(
            vec![
                detail_suggestion(
                    "alpha",
                    "ALPHADETAIL alpha beta gamma delta epsilon zeta eta theta iota ALPHADONE",
                ),
                detail_suggestion(
                    "bravo",
                    "BRAVODETAIL alpha beta gamma delta epsilon zeta eta theta iota BRAVODONE",
                ),
            ],
            0,
        );
        let handler = Arc::new(Mutex::new(handler));
        let parser = parser_with_buffer_and_size("detail-redraw-test ", 24, 120);

        {
            let mut h = handler.lock().expect("handler");
            let mut first = Vec::new();
            h.render_for_detail_redraw(&parser, &mut first);
            let first_output = String::from_utf8_lossy(&first);
            assert!(
                first_output.contains("ALPHADETAIL"),
                "setup should render the initial detail: {first_output:?}"
            );
            let ticket = h.overlay_write_ticket();
            h.commit_overlay_write(ticket);
            assert_eq!(h.displayed_detail_idx_for_test(), Some(0));
        }

        let notify = handler.lock().expect("handler").detail_redraw_notify();
        let notified = notify.notified();
        {
            let mut h = handler.lock().expect("handler");
            let mut immediate = Vec::new();
            let forward = h.process_key(&KeyEvent::ArrowDown, &parser, &mut immediate);
            assert!(forward.is_empty());
            let immediate_output = String::from_utf8_lossy(&immediate);
            assert!(
                immediate_output.contains("ALPHADETAIL"),
                "in-window render should keep showing the previous detail: {immediate_output:?}"
            );
            assert!(
                !immediate_output.contains("BRAVODONE"),
                "in-window render must not show the settled detail yet: {immediate_output:?}"
            );
            assert!(h.detail_debounce_pending_for_test());
            let ticket = h.overlay_write_ticket();
            h.commit_overlay_write(ticket);
        }

        tokio::time::timeout(std::time::Duration::from_millis(200), notified)
            .await
            .expect("detail debounce timer should notify the proxy loop");

        let mut written = Vec::new();
        let outcome = detail_redraw_iteration_to_writer(&handler, &parser, &mut written)
            .expect("detail redraw write should succeed");
        let written_output = String::from_utf8_lossy(&written);
        assert_eq!(outcome, OverlayWriteOutcome::Written);
        assert!(
            written_output.contains("BRAVODONE"),
            "proxy redraw iteration should write the settled detail: {written_output:?}"
        );

        let h = handler.lock().expect("handler");
        assert!(!h.detail_debounce_pending_for_test());
        assert_eq!(h.displayed_detail_idx_for_test(), Some(1));
        assert!(
            h.overlay_write_ticket().render_token.is_none(),
            "overlay render token should be committed by the redraw write"
        );
    }

    /// Spurious-notify path: a detail-debounce timer fires for a popup that
    /// was dismissed before the wakeup arrived. `clear_detail_debounce_pending()`
    /// MUST be called before `render_for_detail_redraw()` — otherwise the
    /// pending flag would stay stuck `true` and silently break ALL future
    /// debounce wakeups for the rest of the session. Verifies the call
    /// order by exercising the dismissed-popup branch end-to-end.
    #[tokio::test]
    async fn detail_redraw_iteration_clears_pending_and_returns_empty_when_popup_dismissed() {
        let handler = InputHandler::new_with_embedded(
            &[std::path::PathBuf::from(".")],
            TerminalProfile::for_ghostty(),
            false,
        )
        .expect("handler")
        .with_popup_widths(20, 40)
        .with_description_box(DescriptionBoxMode::Side, 60, 5, 0)
        .test_with_visible_suggestions(
            vec![detail_suggestion(
                "alpha",
                "ALPHADETAIL alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu",
            )],
            0,
        );
        let handler = Arc::new(Mutex::new(handler));
        let parser = parser_with_buffer_and_size("dismiss-test ", 24, 120);

        // Simulate: a debounce timer was scheduled, then the popup was
        // dismissed (e.g. user pressed Escape) before the wakeup fired.
        {
            let mut h = handler.lock().expect("handler");
            h.set_detail_debounce_pending_for_test(true);
            h.set_visible(false);
            assert!(h.detail_debounce_pending_for_test());
        }

        let mut written = Vec::new();
        let outcome = detail_redraw_iteration_to_writer(&handler, &parser, &mut written)
            .expect("detail redraw write should succeed even when popup was dismissed");

        assert_eq!(
            outcome,
            OverlayWriteOutcome::Empty,
            "render_for_detail_redraw must produce no bytes when popup is dismissed"
        );
        assert!(
            written.is_empty(),
            "no overlay bytes should reach the writer for a dismissed popup, got {written:?}"
        );
        let h = handler.lock().expect("handler");
        assert!(
            !h.detail_debounce_pending_for_test(),
            "clear_detail_debounce_pending must run unconditionally so the next \
             debounce wakeup can re-arm — pending flag stuck true after a dismiss \
             would freeze ALL subsequent debounce timers"
        );
    }

    struct SpawnedTestChild {
        child: Box<dyn portable_pty::Child + Send + Sync>,
        // Held so the slave side of the PTY stays open — dropping the master
        // elsewhere would SIGHUP the child and invalidate the exit code.
        _master: Box<dyn portable_pty::MasterPty + Send>,
    }

    fn spawn_child(argv: &[&str]) -> SpawnedTestChild {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut cmd = CommandBuilder::new(argv[0]);
        for a in &argv[1..] {
            cmd.arg(a);
        }
        let child = pair.slave.spawn_command(cmd).expect("spawn_command");
        drop(pair.slave);
        SpawnedTestChild {
            child,
            _master: pair.master,
        }
    }

    #[test]
    fn wait_with_timeout_returns_before_deadline_for_live_child() {
        let mut spawned = spawn_child(&["sleep", "30"]);
        let pid_before = spawned.child.process_id();
        let start = std::time::Instant::now();
        let code = wait_with_timeout(spawned.child.as_mut(), Duration::from_millis(200));
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(1500),
            "wait_with_timeout must return promptly, took {elapsed:?}"
        );
        assert!(
            matches!(spawned.child.try_wait(), Ok(Some(_))),
            "child must be reaped (pid was {pid_before:?})"
        );
        // portable-pty maps signal-killed children to exit code 1 (since
        // `std::process::ExitStatus::code()` is `None` for signalled
        // termination). The bounded kill-then-reap path must not return 143.
        assert_ne!(
            code, 143,
            "live child must be reaped within bound, not reported as orphan"
        );
    }

    #[test]
    fn wait_with_timeout_kills_child_that_ignores_sigterm() {
        let mut spawned = spawn_child(&["sh", "-c", "trap \"\" TERM; sleep 30"]);
        let start = std::time::Instant::now();
        let code = wait_with_timeout(spawned.child.as_mut(), Duration::from_millis(200));
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(2000),
            "SIGTERM-ignoring child must still be reaped within bound, took {elapsed:?}"
        );
        assert!(
            matches!(spawned.child.try_wait(), Ok(Some(_))),
            "SIGTERM-ignoring child must have been SIGKILLed and reaped"
        );
        assert_ne!(
            code, 143,
            "SIGKILL path must reap the child, not leave it orphaned"
        );
    }

    #[test]
    fn hangup_gives_shell_time_to_run_its_exit_hooks() {
        // Stands in for zsh running `zshexit` or saving history on SIGHUP:
        // the trap needs ~0.5 s, longer than portable-pty's 200 ms between
        // its own SIGHUP and SIGKILL.
        let mut spawned = spawn_child(&[
            "sh",
            "-c",
            "trap 'sleep 0.5; exit 3' HUP; while :; do sleep 0.05; done",
        ]);
        // Let sh install the trap before we hang it up.
        std::thread::sleep(Duration::from_millis(200));
        let code = reap_shell(spawned.child.as_mut(), ShutdownCause::TerminalLost);
        assert_eq!(code, 3, "the shell's SIGHUP handler must run to completion");
    }

    #[test]
    fn hangup_kills_shell_that_ignores_sighup_within_bound() {
        let mut spawned = spawn_child(&["sh", "-c", "trap '' HUP; exec sleep 30"]);
        std::thread::sleep(Duration::from_millis(200));
        let start = std::time::Instant::now();
        reap_shell(spawned.child.as_mut(), ShutdownCause::TerminalLost);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(4),
            "a shell ignoring SIGHUP must still be reaped within bound, took {elapsed:?}"
        );
        assert!(
            matches!(spawned.child.try_wait(), Ok(Some(_))),
            "a shell ignoring SIGHUP must have been SIGKILLed and reaped"
        );
    }

    #[test]
    fn wait_with_timeout_returns_exit_code_of_already_exited_child() {
        let mut spawned = spawn_child(&["sh", "-c", "exit 7"]);
        // Give the shell enough time to exit cleanly.
        std::thread::sleep(Duration::from_millis(200));
        let code = wait_with_timeout(spawned.child.as_mut(), Duration::from_millis(500));
        assert_eq!(
            code, 7,
            "already-exited child must return its real exit code"
        );
    }
}
