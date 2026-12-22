//! Config hot-reload via filesystem watching.
//!
//! Watches `config.toml` for modifications and live-updates the handler's
//! theme, keybindings, trigger chars, popup dimensions, and description-box
//! settings without restarting.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use gc_config::{Background, GhostConfig, IconMode};
use gc_overlay::{parse_style, IconSet, PopupTheme};
use gc_parser::TerminalParser;
use gc_suggest::SuggestionKind;
use notify::{EventKind, RecursiveMode, Watcher};

use crate::commands::CommandRecorder;
use crate::crash;
use crate::handler::{InputHandler, Keybindings};
use crate::passthrough::Passthrough;

/// Handle returned by [`spawn_config_watcher`] that allows the caller to
/// signal the watcher thread to shut down.
pub struct ConfigWatcherHandle {
    shutdown: Arc<AtomicBool>,
    join: tokio::task::JoinHandle<()>,
}

impl ConfigWatcherHandle {
    /// Signal the watcher thread to exit and abort the wrapping task.
    /// The blocking thread checks the flag on each `recv_timeout` cycle
    /// (≤500ms), so it will terminate promptly after this call.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.join.abort();
    }
}

impl Drop for ConfigWatcherHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.join.abort();
    }
}

/// Spawn a background task that watches `config_path` for modifications and
/// hot-reloads runtime-configurable fields into the handler.
///
/// Uses `notify::RecommendedWatcher` with a simple time-based debounce
/// (200ms minimum between reloads) to coalesce rapid write events.
///
/// On reload failure (parse error, invalid theme, etc.) a warning is logged
/// and the previous config is kept. The proxy never crashes from a bad config
/// edit.
pub fn spawn_config_watcher(
    config_path: PathBuf,
    handler: Arc<Mutex<InputHandler>>,
    parser: Arc<Mutex<TerminalParser>>,
    passthrough: Arc<Passthrough>,
) -> Result<ConfigWatcherHandle> {
    let (tx, rx) = std::sync::mpsc::channel::<notify::Result<notify::Event>>();

    let watch_dir = config_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let mut watcher = notify::RecommendedWatcher::new(tx, notify::Config::default())?;
    watcher.watch(&watch_dir, RecursiveMode::NonRecursive)?;

    let config_file_name = config_path
        .file_name()
        .map(|f| f.to_os_string())
        .unwrap_or_default();

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_clone = Arc::clone(&shutdown);

    let join = tokio::task::spawn_blocking(move || {
        // Keep watcher alive for the lifetime of this blocking task.
        let _watcher = watcher;
        let mut last_reload = Instant::now() - std::time::Duration::from_secs(1);
        let debounce = Duration::from_millis(200);
        let poll_interval = Duration::from_millis(500);

        loop {
            // Check shutdown flag before blocking on recv
            if shutdown_clone.load(Ordering::Acquire) {
                break;
            }

            let event_result = match rx.recv_timeout(poll_interval) {
                Ok(result) => result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let event = match event_result {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("config watcher error: {e}");
                    continue;
                }
            };

            // Only react to modify/create events that touch our config file.
            let dominated_by_config = match event.kind {
                EventKind::Modify(_) | EventKind::Create(_) => event.paths.iter().any(|p| {
                    p.file_name()
                        .map(|f| f == config_file_name)
                        .unwrap_or(false)
                }),
                _ => false,
            };

            if !dominated_by_config {
                continue;
            }

            // Debounce: skip if we reloaded very recently.
            let now = Instant::now();
            if now.duration_since(last_reload) < debounce {
                continue;
            }
            last_reload = now;

            tracing::info!("config.toml changed, reloading...");

            let config = match GhostConfig::load(Some(config_path.as_path())) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("config reload failed (parse): {e}");
                    continue;
                }
            };

            let applied =
                crash::contain("config reload", || apply_config_reload(&handler, &config));
            let Ok(applied) = applied else {
                passthrough.engage("config reload");
                break;
            };
            match applied {
                Ok(()) => {
                    tracing::info!("config reloaded successfully");
                    if config.theme.is_auto() && !passthrough.is_engaged() {
                        crate::background::query(&parser);
                    }
                    tracing::debug!(
                        "note: changes to delay_ms, max_results, providers, spec_dirs, \
                         and [experimental] require a restart to take effect"
                    );
                }
                Err(e) => {
                    tracing::warn!("config reload failed: {e}");
                }
            }
        }
    });

    Ok(ConfigWatcherHandle { shutdown, join })
}

/// Apply a freshly-loaded [`GhostConfig`] to the live handler.
///
/// This is the seam exercised by an actual hot-reload: it resolves the theme
/// and keybindings, checks `history.ignore`, forwards every runtime-configurable field through
/// [`InputHandler::update_config`], and writes any cleanup bytes the handler
/// staged. Extracted from the file-watcher loop so it is callable (and
/// testable) without driving `notify` events.
///
/// Returns `Err` on theme/keybinding resolution failure or a poisoned handler
/// lock; the caller keeps the previous config and never crashes.
fn apply_config_reload(handler: &Arc<Mutex<InputHandler>>, config: &GhostConfig) -> Result<()> {
    let theme = build_popup_theme(config, Background::Dark)
        .map_err(|e| anyhow::anyhow!("theme styles: {e}"))?;
    let auto_themes =
        build_auto_themes(config).map_err(|e| anyhow::anyhow!("theme styles: {e}"))?;

    let keybindings = Keybindings::from_config(&config.keybindings)
        .map_err(|e| anyhow::anyhow!("keybindings: {e}"))?;

    let recorder = CommandRecorder::from_config(&config.history)?;

    let (cleanup, cleanup_ticket) = {
        let mut h = handler
            .lock()
            .map_err(|e| anyhow::anyhow!("handler lock poisoned: {e}"))?;
        let cleanup = h.update_config(
            theme,
            keybindings,
            &config.trigger.auto_chars,
            config.popup.max_visible,
            config.popup.feedback_dismiss_ms,
            config.trigger.auto_trigger,
            config.popup.min_width,
            config.popup.max_width,
            config.popup.description_box,
            config.popup.description_box_max_width,
            config.popup.description_box_lines,
            config.popup.description_box_debounce_ms,
            config.popup.render_block_ms as u64,
            config.popup.tab_accepts_top,
        );
        h.set_wrap_navigation(config.popup.wrap_navigation);
        h.set_ghost_text(config.popup.ghost_text);
        h.configure_previews(&config.popup);
        h.set_command_recorder(recorder);
        h.set_auto_themes(auto_themes);
        (cleanup, h.overlay_write_ticket())
    };
    if !cleanup.is_empty() {
        if let Err(e) = crate::proxy::write_overlay_if_current(handler, cleanup_ticket, &cleanup) {
            tracing::debug!("config reload cleanup write/flush failed: {e}");
        }
    }

    Ok(())
}

/// The themes for a dark and a light background if the preset is `auto`.
pub(crate) fn build_auto_themes(config: &GhostConfig) -> Result<Option<[PopupTheme; 2]>> {
    if !config.theme.is_auto() {
        return Ok(None);
    }
    Ok(Some([
        build_popup_theme(config, Background::Dark)?,
        build_popup_theme(config, Background::Light)?,
    ]))
}

/// The icons that `popup.icons` and `[theme.icons]` ask for.
pub fn icon_set(config: &GhostConfig) -> IconSet {
    let icons = &config.theme.icons;
    let overrides: Vec<_> = [
        (SuggestionKind::Command, &icons.command),
        (SuggestionKind::Subcommand, &icons.subcommand),
        (SuggestionKind::Flag, &icons.flag),
        (SuggestionKind::FilePath, &icons.file_path),
        (SuggestionKind::Directory, &icons.directory),
        (SuggestionKind::GitBranch, &icons.git_branch),
        (SuggestionKind::GitTag, &icons.git_tag),
        (SuggestionKind::GitRemote, &icons.git_remote),
        (SuggestionKind::History, &icons.history),
        (SuggestionKind::EnvVar, &icons.env_var),
        (SuggestionKind::ProviderValue, &icons.provider_value),
        (SuggestionKind::EnumValue, &icons.enum_value),
    ]
    .into_iter()
    .filter_map(|(kind, icon)| Some((kind, icon.as_deref()?)))
    .collect();
    match config.popup.icons {
        IconMode::Nerd => IconSet::nerd(&overrides),
        IconMode::Ascii => IconSet::ascii(&overrides),
        IconMode::None => IconSet::none(),
    }
}

/// Build a `PopupTheme` from the config: the preset (for `auto`, the one for
/// `background`) merged with user overrides, with each style string parsed.
pub(crate) fn build_popup_theme(
    config: &GhostConfig,
    background: Background,
) -> Result<PopupTheme> {
    let resolved = config
        .theme
        .resolve(background)
        .map_err(|e| anyhow::anyhow!("theme preset: {e}"))?;
    Ok(PopupTheme {
        selected_on: parse_style(&resolved.selected)
            .map_err(|e| anyhow::anyhow!("invalid theme.selected: {e}"))?,
        description_on: parse_style(&resolved.description)
            .map_err(|e| anyhow::anyhow!("invalid theme.description: {e}"))?,
        feedback_loading_on: parse_style(&resolved.feedback_loading)
            .map_err(|e| anyhow::anyhow!("invalid theme.feedback_loading: {e}"))?,
        feedback_empty_on: parse_style(&resolved.feedback_empty)
            .map_err(|e| anyhow::anyhow!("invalid theme.feedback_empty: {e}"))?,
        feedback_error_on: parse_style(&resolved.feedback_error)
            .map_err(|e| anyhow::anyhow!("invalid theme.feedback_error: {e}"))?,
        danger_on: parse_style(&resolved.danger)
            .map_err(|e| anyhow::anyhow!("invalid theme.danger: {e}"))?,
        ghost_text_on: parse_style(&resolved.ghost_text)
            .map_err(|e| anyhow::anyhow!("invalid theme.ghost_text: {e}"))?,
        match_highlight_on: parse_style(&resolved.match_highlight)
            .map_err(|e| anyhow::anyhow!("invalid theme.match_highlight: {e}"))?,
        item_text_on: parse_style(&resolved.item_text)
            .map_err(|e| anyhow::anyhow!("invalid theme.item_text: {e}"))?,
        scrollbar_on: parse_style(&resolved.scrollbar)
            .map_err(|e| anyhow::anyhow!("invalid theme.scrollbar: {e}"))?,
        border_on: parse_style(&resolved.border)
            .map_err(|e| anyhow::anyhow!("invalid theme.border: {e}"))?,
        git_modified_on: parse_style(&resolved.git_modified)
            .map_err(|e| anyhow::anyhow!("invalid theme.git_modified: {e}"))?,
        git_staged_on: parse_style(&resolved.git_staged)
            .map_err(|e| anyhow::anyhow!("invalid theme.git_staged: {e}"))?,
        git_untracked_on: parse_style(&resolved.git_untracked)
            .map_err(|e| anyhow::anyhow!("invalid theme.git_untracked: {e}"))?,
        git_conflicted_on: parse_style(&resolved.git_conflicted)
            .map_err(|e| anyhow::anyhow!("invalid theme.git_conflicted: {e}"))?,
        borders: config.popup.borders,
        spinner: config.popup.spinner,
        show_provider_errors: config.popup.show_provider_errors,
        icons: icon_set(config),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_popup_theme_valid() {
        let mut config = GhostConfig::default();
        config.popup.borders = true;
        let result = build_popup_theme(&config, Background::Dark);
        assert!(result.is_ok());
        assert!(result.unwrap().borders);
    }

    #[test]
    fn auto_theme_keeps_the_known_background_across_reloads() {
        let handler = Arc::new(Mutex::new(
            InputHandler::new(&[], gc_terminal::TerminalProfile::for_ghostty())
                .expect("handler builds"),
        ));
        let selected = || handler.lock().unwrap().theme().selected_on.clone();
        let preset =
            |name: &str| parse_style(&gc_config::preset_values(name).unwrap().selected).unwrap();
        let mut config = GhostConfig::default();
        config.theme.preset = gc_config::AUTO_PRESET.into();
        config.theme.auto_dark = "nord".into();
        apply_config_reload(&handler, &config).unwrap();
        assert_eq!(selected(), preset("nord"));

        handler.lock().unwrap().set_background(Background::Light);
        assert_eq!(selected(), preset("light"));
        config.theme.auto_light = "solarized".into();
        apply_config_reload(&handler, &config).unwrap();
        assert_eq!(selected(), preset("solarized"));

        config.theme.preset = "dracula".into();
        apply_config_reload(&handler, &config).unwrap();
        handler.lock().unwrap().set_background(Background::Dark);
        assert_eq!(selected(), preset("dracula"));
    }

    #[test]
    fn icon_settings_reach_the_theme() {
        let mut config: GhostConfig = toml::from_str(
            "[popup]\nicons = \"ascii\"\n[theme.icons]\ngit_branch = \"b\"\nenum_value = \"e\"",
        )
        .unwrap();
        let theme = build_popup_theme(&config, Background::Dark).unwrap();
        assert_eq!(
            theme.icons,
            IconSet::ascii(&[
                (SuggestionKind::GitBranch, "b"),
                (SuggestionKind::EnumValue, "e")
            ])
        );
        config.popup.icons = IconMode::None;
        assert_eq!(icon_set(&config), IconSet::none());
        assert_eq!(icon_set(&GhostConfig::default()), IconSet::default());
    }

    /// A live config reload must carry `popup.render_block_ms` all the way
    /// through `apply_config_reload` into the handler. Exercises the real
    /// `GhostConfig -> config_watch -> InputHandler` seam — not a direct
    /// `update_config` call — so the test fails if `apply_config_reload`
    /// ever stops forwarding the field.
    #[test]
    fn render_block_ms_propagates_on_config_reload() {
        let handler = Arc::new(Mutex::new(
            InputHandler::new_with_embedded(
                &[],
                gc_terminal::TerminalProfile::for_ghostty(),
                false,
            )
            .expect("handler builds"),
        ));
        assert_eq!(
            handler.lock().unwrap().render_block_ms(),
            80,
            "default render_block_ms should be 80"
        );

        let mut config = GhostConfig::default();
        config.popup.render_block_ms = 150;

        apply_config_reload(&handler, &config).expect("config reload applies");

        assert_eq!(handler.lock().unwrap().render_block_ms(), 150);
    }

    /// `popup.tab_accepts_top` must travel the same `GhostConfig ->
    /// config_watch -> InputHandler` seam as `render_block_ms` — it is the
    /// last positional arg threaded through `update_config`, so this guards
    /// against `apply_config_reload` dropping it on a live reload.
    #[test]
    fn tab_accepts_top_propagates_on_config_reload() {
        let handler = Arc::new(Mutex::new(
            InputHandler::new_with_embedded(
                &[],
                gc_terminal::TerminalProfile::for_ghostty(),
                false,
            )
            .expect("handler builds"),
        ));
        assert!(
            !handler.lock().unwrap().tab_accepts_top(),
            "default tab_accepts_top should be false"
        );

        let mut config = GhostConfig::default();
        config.popup.tab_accepts_top = true;

        apply_config_reload(&handler, &config).expect("config reload applies");

        assert!(
            handler.lock().unwrap().tab_accepts_top(),
            "reload should propagate tab_accepts_top = true into the handler"
        );
    }

    /// Drives the full hot-reload seam end-to-end: an on-disk config.toml,
    /// the real `notify::RecommendedWatcher` (kind filter + 200ms debounce +
    /// `GhostConfig::load`), and the handler update. The pure-Rust test
    /// above (`render_block_ms_propagates_on_config_reload`) only exercises
    /// `apply_config_reload`; if the event-kind filter or `file_name` match
    /// silently drops a `Modify` event for an in-place rewrite, the
    /// single-field reload never reaches `update_config` in production —
    /// this test catches that regression.
    ///
    /// Timeout is 5s to tolerate slow CI; the notify backend on macOS is
    /// fsevents and typically delivers events within ~100ms.
    #[test]
    fn render_block_ms_propagates_through_file_watcher() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        rt.block_on(async {
            let dir = tempfile::tempdir().expect("tempdir");
            let config_path = dir.path().join("config.toml");

            // Seed with a starting value so the second write is an in-place
            // Modify (not a Create) — exercises the EventKind::Modify branch
            // of the kind filter.
            std::fs::write(&config_path, "[popup]\nrender_block_ms = 90\n").expect("seed config");

            let handler = Arc::new(Mutex::new(
                InputHandler::new_with_embedded(
                    &[],
                    gc_terminal::TerminalProfile::for_ghostty(),
                    false,
                )
                .expect("handler builds"),
            ));
            // Sanity: default render_block_ms before the watcher fires.
            assert_eq!(handler.lock().unwrap().render_block_ms(), 80);

            let watcher_handle = spawn_config_watcher(
                config_path.clone(),
                Arc::clone(&handler),
                Arc::new(Mutex::new(TerminalParser::new(24, 80))),
                Arc::new(Passthrough::new(Arc::clone(&handler))),
            )
            .expect("watcher spawns");

            // The 200ms debounce treats events as "recent" if last_reload
            // was within the window. Wait past it before the meaningful
            // write to guarantee this edit is not coalesced with a startup
            // event (notify sometimes emits a creation/touch event during
            // watcher registration).
            tokio::time::sleep(Duration::from_millis(300)).await;

            // Trigger the reload: rewrite with the target value.
            std::fs::write(&config_path, "[popup]\nrender_block_ms = 150\n")
                .expect("rewrite config");

            // Poll the handler for up to 5s for the new value to land.
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut observed = handler.lock().unwrap().render_block_ms();
            while observed != 150 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
                observed = handler.lock().unwrap().render_block_ms();
            }

            watcher_handle.shutdown();

            assert_eq!(
                observed, 150,
                "watcher did not propagate render_block_ms within 5s; \
                 the notify event-kind filter or file_name match likely \
                 dropped the Modify event"
            );
        });
    }
}
