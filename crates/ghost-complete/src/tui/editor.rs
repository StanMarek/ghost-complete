use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gc_config::GhostConfig;
use toml_edit::Value;

use super::app::{App, EditState, Focus, Prompt};
use super::fields::{self, FieldType};
use super::toml_patch::{self, StaleConfigError};

/// Convert a char-based cursor position to a byte index in a string.
/// Cursor 0 = byte 0, cursor N = byte offset of the Nth char.
fn char_to_byte_index(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(byte, _)| byte)
        .unwrap_or(s.len())
}

/// Handle a key event, dispatching to navigation or edit mode as appropriate.
pub fn handle_key(app: &mut App, key: KeyEvent) {
    // Modal prompts take priority over every other binding — until the user
    // answers, nothing else happens.
    if let Some(prompt) = app.prompt {
        handle_prompt_key(app, prompt, key);
        return;
    }

    // Global keys (always active)
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        request_quit(app);
        return;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s') {
        save(app);
        return;
    }

    // Edit mode
    if let EditState::Text {
        ref mut buffer,
        ref mut cursor,
    } = app.edit_state
    {
        match key.code {
            KeyCode::Esc => {
                app.edit_state = EditState::None;
            }
            KeyCode::Enter => {
                apply_edit(app);
            }
            KeyCode::Backspace if *cursor > 0 => {
                *cursor -= 1;
                let byte_idx = char_to_byte_index(buffer, *cursor);
                buffer.remove(byte_idx);
            }
            KeyCode::Left => {
                *cursor = cursor.saturating_sub(1);
            }
            KeyCode::Right if *cursor < buffer.chars().count() => {
                *cursor += 1;
            }
            KeyCode::Char(c) => {
                let byte_idx = char_to_byte_index(buffer, *cursor);
                buffer.insert(byte_idx, c);
                *cursor += 1;
            }
            _ => {}
        }
        return;
    }

    // Navigation mode (EditState::None)
    match key.code {
        // Esc with an active filter clears the filter first; only a second
        // Esc (or `q`) reaches the quit path. Matches vim/less muscle memory
        // and prevents "I just wanted to drop the filter, why am I being
        // asked to discard unsaved edits?".
        KeyCode::Esc if app.filter.is_some() => {
            app.filter = None;
            app.field_scroll = 0;
            app.field_idx = 0;
        }
        KeyCode::Char('q') | KeyCode::Esc => {
            request_quit(app);
        }
        KeyCode::Char('/') => {
            app.filter = Some(String::new());
            app.field_scroll = 0;
            app.field_idx = 0;
            app.focus = Focus::Fields;
            app.prompt = Some(Prompt::FilterInput);
        }
        KeyCode::Char('p') => {
            app.show_preview = !app.show_preview;
        }
        KeyCode::PageDown => {
            app.field_scroll = app.field_scroll.saturating_add(10);
        }
        KeyCode::PageUp => {
            app.field_scroll = app.field_scroll.saturating_sub(10);
        }
        KeyCode::Home => {
            app.field_scroll = 0;
        }
        KeyCode::End => {
            app.field_scroll = u16::MAX;
        }
        KeyCode::Tab | KeyCode::BackTab => {
            app.focus = match app.focus {
                Focus::Sections => Focus::Fields,
                Focus::Fields => Focus::Sections,
            };
            app.field_idx = 0;
        }
        KeyCode::Up | KeyCode::Char('k') => match app.focus {
            Focus::Sections => {
                app.section_idx = app.section_idx.saturating_sub(1);
                app.field_idx = 0;
            }
            Focus::Fields => {
                app.field_idx = app.field_idx.saturating_sub(1);
            }
        },
        KeyCode::Down | KeyCode::Char('j') => match app.focus {
            Focus::Sections => {
                let max = super::fields::SECTIONS.len().saturating_sub(1);
                if app.section_idx < max {
                    app.section_idx += 1;
                    app.field_idx = 0;
                }
            }
            Focus::Fields => {
                let max = app.displayed_fields().len().saturating_sub(1);
                if app.field_idx < max {
                    app.field_idx += 1;
                }
            }
        },
        KeyCode::Enter | KeyCode::Char(' ') => match app.focus {
            Focus::Sections => {
                app.focus = Focus::Fields;
                app.field_idx = 0;
            }
            Focus::Fields => {
                start_edit(app);
            }
        },
        _ => {}
    }
}

fn start_edit(app: &mut App) {
    // Use `displayed_fields` so editing while filtered targets the filtered
    // row, not the section-indexed row underneath.
    let fields = app.displayed_fields();
    let Some(field) = fields.get(app.field_idx) else {
        return;
    };

    let current_value = app.field_value(field);
    let section = field.section;
    let key = field.key;

    match field.field_type {
        FieldType::Bool => {
            // Toggle immediately
            let new_val = if current_value == "true" {
                Value::from(false)
            } else {
                Value::from(true)
            };
            apply_field_change(app, section, key, new_val);
        }
        FieldType::Enum(options) => {
            // Cycle to next option
            let current_idx = options
                .iter()
                .position(|o| *o == current_value)
                .unwrap_or(0);
            let next_idx = (current_idx + 1) % options.len();
            apply_field_change(
                app,
                section,
                key,
                toml_patch::string_value(options[next_idx]),
            );
        }
        _ => {
            // Enter text edit mode
            let buffer = current_value.clone();
            let cursor = buffer.chars().count();
            app.edit_state = EditState::Text { buffer, cursor };
        }
    }
}

fn apply_edit(app: &mut App) {
    let EditState::Text { ref buffer, .. } = app.edit_state else {
        return;
    };
    let buffer = buffer.clone();

    let fields = app.displayed_fields();
    let Some(field) = fields.get(app.field_idx) else {
        app.edit_state = EditState::None;
        return;
    };

    let section = field.section;
    let key = field.key;
    let field_key = format!("{section}.{key}");

    if fields::supports_inherit(field) && buffer == super::app::INHERIT_SENTINEL {
        apply_field_removal(app, section, key);
        app.edit_state = EditState::None;
        return;
    }

    // Build the TOML value. Strings go through `Value::from` to handle
    // embedded quotes/backslashes; numeric/array literals are parsed.
    let value_result = match field.field_type {
        FieldType::StyleString | FieldType::Icon => Ok(toml_patch::string_value(&buffer)),
        FieldType::Regex => gc_pty::parse_ignore_pattern(&buffer)
            .map(|_| toml_patch::string_value(&buffer))
            // The lines before the last one draw the pattern.
            .map_err(|e| {
                let error = e.root_cause().to_string();
                anyhow::anyhow!("{}", error.lines().last().unwrap_or_default())
            }),
        FieldType::Keys => keys_value(&buffer),
        _ => toml_patch::parse_value(&buffer),
    };

    match value_result {
        Ok(value) => {
            apply_field_change(app, section, key, value);
        }
        Err(e) => {
            set_error(app, &field_key, format!("Invalid value: {e}"));
        }
    }
    app.edit_state = EditState::None;
}

/// A keybinding as typed: `tab`, `tab, ctrl+y`, or a TOML array. The separator
/// is a comma and a space, because `alt+,` is a key name.
fn keys_value(input: &str) -> anyhow::Result<Value> {
    let input = input.trim();
    if input.starts_with('[') {
        return toml_patch::parse_value(input);
    }
    if input.contains(", ") {
        return Ok(Value::Array(input.split(", ").map(str::trim).collect()));
    }
    Ok(toml_patch::string_value(input))
}

fn apply_field_change(app: &mut App, section: &str, key: &str, toml_value: Value) {
    let field_key = format!("{section}.{key}");

    match toml_patch::patch_toml(&app.raw_toml, section, key, toml_value) {
        Ok(new_toml) => commit_toml_update(app, field_key, new_toml),
        Err(e) => {
            let msg = format!("Patch failed: {e}");
            set_error(app, &field_key, msg);
        }
    }
}

fn apply_field_removal(app: &mut App, section: &str, key: &str) {
    let field_key = format!("{section}.{key}");

    match toml_patch::remove_key(&app.raw_toml, section, key) {
        Ok(new_toml) => commit_toml_update(app, field_key, new_toml),
        Err(e) => {
            let msg = format!("Patch failed: {e}");
            set_error(app, &field_key, msg);
        }
    }
}

/// Pull an integer literal out of the raw TOML before serde's saturating
/// deserializer collapses out-of-range u16 values to 65535. Returns `None`
/// for missing keys, non-integer literals, or malformed TOML.
fn raw_integer_field(raw_toml: &str, section: &str, key: &str) -> Option<i64> {
    let root: toml::Value = toml::from_str(raw_toml).ok()?;
    let mut current = &root;
    for part in section.split('.') {
        current = current.as_table()?.get(part)?;
    }
    current.as_table()?.get(key)?.as_integer()
}

fn commit_toml_update(app: &mut App, field_key: String, new_toml: String) {
    if new_toml == app.raw_toml {
        app.errors.retain(|(k, _)| k != &field_key);
        return;
    }

    // Surface u16 overflows before serde silently saturates them at 65535.
    // The schema's `deserialize_saturating_u16` clips anything over u16::MAX to
    // 65535, which `normalize()` then clamps further. Without this pre-check
    // the user sees no feedback for clearly-out-of-range values.
    let u16_overflow = {
        let parts: Vec<&str> = field_key.rsplitn(2, '.').collect();
        if let [key, section] = parts.as_slice() {
            let is_u16 = app
                .all_fields
                .iter()
                .any(|f| f.section == *section && f.key == *key && f.field_type == FieldType::U16);
            if is_u16 {
                raw_integer_field(&new_toml, section, key)
                    .filter(|n| !(0..=i64::from(u16::MAX)).contains(n))
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(n) = u16_overflow {
        set_error(
            app,
            &field_key,
            format!("value {n} out of range: must fit in u16 (0-{})", u16::MAX),
        );
        return;
    }

    match toml::from_str::<GhostConfig>(&new_toml) {
        Ok(new_config) => {
            if let Err(e) = new_config.theme.validate() {
                set_error(app, &field_key, format!("Invalid value: {e}"));
                return;
            }

            if let Some(action) = field_key.strip_prefix("keybindings.") {
                let invalid = new_config
                    .keybindings
                    .actions()
                    .into_iter()
                    .filter(|(name, _)| *name == action)
                    .flat_map(|(_, keys)| &keys.0)
                    .find_map(|key| gc_pty::parse_key_name(key).err());
                if let Some(e) = invalid {
                    set_error(app, &field_key, format!("Invalid value: {e}"));
                    return;
                }
            }

            let mut normalized = new_config.clone();
            normalized.normalize();
            if normalized.popup.max_visible != new_config.popup.max_visible {
                set_error(
                    app,
                    &field_key,
                    format!(
                        "value {} out of range: would be clamped to {}",
                        new_config.popup.max_visible, normalized.popup.max_visible
                    ),
                );
                return;
            }
            if normalized.suggest.max_results != new_config.suggest.max_results {
                set_error(
                    app,
                    &field_key,
                    format!(
                        "value {} out of range: would be clamped to {}",
                        new_config.suggest.max_results, normalized.suggest.max_results
                    ),
                );
                return;
            }
            if normalized.popup.feedback_dismiss_ms != new_config.popup.feedback_dismiss_ms {
                set_error(
                    app,
                    &field_key,
                    format!(
                        "value {} out of range: would be clamped to {}",
                        new_config.popup.feedback_dismiss_ms, normalized.popup.feedback_dismiss_ms
                    ),
                );
                return;
            }
            if normalized.popup.render_block_ms != new_config.popup.render_block_ms {
                set_error(
                    app,
                    &field_key,
                    format!(
                        "value {} out of range: would be clamped to {}",
                        new_config.popup.render_block_ms, normalized.popup.render_block_ms
                    ),
                );
                return;
            }

            app.raw_toml = new_toml;
            app.config = new_config;
            app.dirty = true;
            app.errors.retain(|(k, _)| k != &field_key);
        }
        Err(e) => {
            set_error(app, &field_key, format!("Invalid value: {e}"));
        }
    }
}

fn set_error(app: &mut App, key: &str, msg: String) {
    if let Some((_, existing)) = app.errors.iter_mut().find(|(k, _)| k == key) {
        *existing = msg;
    } else {
        app.errors.push((key.to_string(), msg));
    }
}

/// User-initiated quit (q, Esc, Ctrl+C). If dirty, stash the request behind a
/// confirmation prompt so unsaved edits aren't lost to a stray keystroke.
fn request_quit(app: &mut App) {
    if app.dirty {
        app.prompt = Some(Prompt::ConfirmQuit);
    } else {
        app.should_quit = true;
    }
}

fn handle_prompt_key(app: &mut App, prompt: Prompt, key: KeyEvent) {
    match prompt {
        Prompt::ConfirmQuit => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                app.prompt = None;
                app.should_quit = true;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                app.prompt = None;
            }
            KeyCode::Char('s') | KeyCode::Char('S') => {
                app.prompt = None;
                save(app);
                // Only quit if the save actually cleared dirty; otherwise the
                // user stays in the editor to see the error.
                if !app.dirty && !app.errors.iter().any(|(k, _)| k == "save") {
                    app.should_quit = true;
                }
            }
            _ => {}
        },
        Prompt::FileChangedOnDisk => match key.code {
            KeyCode::Char('r') | KeyCode::Char('R') => {
                app.prompt = None;
                reload_from_disk(app);
            }
            KeyCode::Char('o') | KeyCode::Char('O') => {
                // Overwrite: drop the stale mtime so the next save bypasses
                // the check, then retry.
                app.prompt = None;
                app.loaded_mtime = None;
                save(app);
            }
            KeyCode::Char('c') | KeyCode::Char('C') | KeyCode::Esc => {
                app.prompt = None;
            }
            _ => {}
        },
        Prompt::FilterInput => match key.code {
            KeyCode::Enter => {
                // Commit: keep `app.filter` as the active query, dismiss the
                // prompt. If the user committed an empty string, drop the
                // filter entirely so the section view returns.
                app.prompt = None;
                if matches!(&app.filter, Some(s) if s.is_empty()) {
                    app.filter = None;
                }
            }
            KeyCode::Esc => {
                // Cancel: discard the filter entirely.
                app.prompt = None;
                app.filter = None;
                app.field_scroll = 0;
                app.field_idx = 0;
            }
            KeyCode::Backspace => {
                if let Some(s) = &mut app.filter {
                    s.pop();
                    app.field_idx = 0;
                }
            }
            KeyCode::Char(c) => {
                if let Some(s) = &mut app.filter {
                    s.push(c);
                    app.field_idx = 0;
                    app.field_scroll = 0;
                }
            }
            _ => {}
        },
    }
}

fn reload_from_disk(app: &mut App) {
    match std::fs::read_to_string(&app.config_path) {
        Ok(raw) => match toml::from_str::<GhostConfig>(&raw) {
            Ok(cfg) => {
                app.config = cfg;
                app.raw_toml = raw;
                app.dirty = false;
                app.errors.retain(|(k, _)| k != "save");
                app.refresh_loaded_mtime();
            }
            Err(e) => {
                set_error(app, "save", format!("Reload parse failed: {e}"));
            }
        },
        Err(e) => {
            set_error(app, "save", format!("Reload failed: {e}"));
        }
    }
}

fn save(app: &mut App) {
    if !app.dirty {
        return;
    }

    // Create backup on first save. We no longer pre-check `.exists()` — the
    // read inside `backup_config` surfaces NotFound naturally, which we treat
    // as "nothing to back up, first-time save" rather than an error.
    if !app.backup_created {
        match toml_patch::backup_config(&app.config_path) {
            Ok(_) => {
                app.backup_created = true;
            }
            Err(e) => {
                let is_missing = e
                    .downcast_ref::<std::io::Error>()
                    .map(|ioe| ioe.kind() == std::io::ErrorKind::NotFound)
                    .unwrap_or(false);
                if is_missing {
                    // First-time save of a brand-new config — nothing to back up.
                    app.backup_created = true;
                } else {
                    set_error(app, "save", format!("Backup failed: {e}"));
                    return;
                }
            }
        }
    }

    // Validate theme before saving
    if let Err(e) = app.config.theme.validate() {
        set_error(app, "save", format!("Theme invalid: {e}"));
        return;
    }

    match toml_patch::save_config_with_expected_mtime(
        &app.config_path,
        &app.raw_toml,
        app.loaded_mtime,
    ) {
        Ok(()) => {
            app.dirty = false;
            app.errors.retain(|(k, _)| k != "save");
            app.refresh_loaded_mtime();
        }
        Err(e) => {
            if e.downcast_ref::<StaleConfigError>().is_some() {
                // External edit detected — bounce to a prompt so the user can
                // decide between reload, overwrite, or cancel.
                app.prompt = Some(Prompt::FileChangedOnDisk);
                set_error(
                    app,
                    "save",
                    "File changed on disk — choose an action".to_string(),
                );
            } else {
                set_error(app, "save", format!("Save failed: {e}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_app(raw_toml: &str) -> App {
        let config: GhostConfig = toml::from_str(raw_toml).unwrap_or_default();
        App::new(
            config,
            raw_toml.to_string(),
            PathBuf::from("/tmp/unused.toml"),
        )
    }

    /// Edit `keybindings.accept` to `typed`; returns the resulting keys and
    /// the error shown, if any.
    fn edit_accept_keys(typed: &str) -> (Vec<String>, Option<String>) {
        let mut app = make_app("");
        app.filter = Some("accept the selected".to_string());
        assert_eq!(app.displayed_fields()[0].key, "accept");
        app.edit_state = EditState::Text {
            buffer: typed.to_string(),
            cursor: 0,
        };
        apply_edit(&mut app);
        let error = app.errors.first().map(|(_, msg)| msg.clone());
        (app.config.keybindings.accept.0, error)
    }

    #[test]
    fn icon_edits_are_validated_saved_and_removed() {
        let mut app = make_app("[theme]\npreset = \"nord\"\n");
        app.section_idx = fields::SECTIONS
            .iter()
            .position(|s| *s == "theme.icons")
            .unwrap();
        app.field_idx = app
            .displayed_fields()
            .iter()
            .position(|f| f.key == "git_branch")
            .unwrap();
        let mut edit = |text: &str| {
            app.edit_state = EditState::Text {
                buffer: text.into(),
                cursor: 0,
            };
            apply_edit(&mut app);
            (app.config.theme.icons.git_branch.clone(), app.errors.len())
        };
        assert_eq!(edit("br"), (Some("br".into()), 0));
        assert_eq!(edit("branch"), (Some("br".into()), 1));
        assert_eq!(edit(crate::tui::app::INHERIT_SENTINEL), (None, 0));
    }

    #[test]
    fn keybinding_edit_accepts_one_or_several_keys() {
        for (typed, keys) in [
            ("shift+tab", vec!["shift+tab"]),
            ("tab, ctrl+y", vec!["tab", "ctrl+y"]),
            ("alt+,, tab", vec!["alt+,", "tab"]),
            ("alt+,", vec!["alt+,"]),
            ("[\"tab\", \"f1\"]", vec!["tab", "f1"]),
            ("[]", vec![]),
        ] {
            let (got, error) = edit_accept_keys(typed);
            assert_eq!(error, None, "{typed}");
            assert_eq!(got, keys, "{typed}");
        }
    }

    #[test]
    fn keybinding_edit_rejects_unknown_keys() {
        for typed in ["", "banana", "tab, ctrl+c", "5]", "[5]"] {
            let (keys, error) = edit_accept_keys(typed);
            assert!(error.is_some(), "{typed:?} must be rejected");
            assert_eq!(keys, vec!["tab"]);
        }
    }

    #[test]
    fn apply_field_change_rejects_out_of_range_max_visible() {
        let mut app = make_app("[popup]\nmax_visible = 8\n");
        apply_field_change(&mut app, "popup", "max_visible", Value::from(100_000));
        assert!(!app.dirty, "out-of-range value must not be committed");
        let err = app
            .errors
            .iter()
            .find(|(k, _)| k == "popup.max_visible")
            .expect("error should be recorded");
        assert!(err.1.contains("out of range"), "got: {}", err.1);
        assert!(err.1.contains("clamped"), "got: {}", err.1);
    }

    #[test]
    fn apply_field_change_rejects_out_of_range_max_results() {
        let mut app = make_app("[suggest]\nmax_results = 50\n");
        apply_field_change(&mut app, "suggest", "max_results", Value::from(20_000));
        assert!(!app.dirty);
        assert!(app
            .errors
            .iter()
            .any(|(k, v)| k == "suggest.max_results" && v.contains("out of range")));
    }

    #[test]
    fn apply_field_change_accepts_in_range() {
        let mut app = make_app("[popup]\nmax_visible = 8\n");
        apply_field_change(&mut app, "popup", "max_visible", Value::from(12));
        assert!(app.dirty, "in-range value must commit");
        assert!(app.errors.is_empty());
    }

    #[test]
    fn apply_field_change_rejects_zero_max_visible() {
        let mut app = make_app("[popup]\nmax_visible = 8\n");
        apply_field_change(&mut app, "popup", "max_visible", Value::from(0));
        assert!(!app.dirty, "zero must not be committed");
        assert!(app
            .errors
            .iter()
            .any(|(k, v)| k == "popup.max_visible" && v.contains("clamped")));
    }

    #[test]
    fn apply_field_change_rejects_invalid_theme_style() {
        let mut app = make_app("[theme]\npreset = \"dark\"\n");
        apply_field_change(
            &mut app,
            "theme",
            "selected",
            toml_patch::string_value("not-a-valid-style-token"),
        );

        assert!(!app.dirty, "invalid theme style must not be committed");
        assert!(app
            .errors
            .iter()
            .any(|(k, v)| k == "theme.selected" && v.contains("invalid theme.selected")));
    }

    #[test]
    fn apply_edit_can_restore_theme_inherit() {
        let mut app = make_app("[theme]\npreset = \"dark\"\nselected = \"reverse\"\n");
        app.section_idx = super::super::fields::SECTIONS
            .iter()
            .position(|section| *section == "theme")
            .expect("theme section should exist");
        app.field_idx = app
            .current_section_fields()
            .iter()
            .position(|field| field.key == "selected")
            .expect("theme.selected should exist");
        app.edit_state = EditState::Text {
            buffer: "<inherit>".to_string(),
            cursor: "<inherit>".chars().count(),
        };

        apply_edit(&mut app);

        assert!(app.dirty, "restoring inherit should mark the app dirty");
        assert_eq!(app.config.theme.selected, None);
        assert!(
            !app.raw_toml.contains("selected ="),
            "theme override should be removed from raw TOML"
        );
    }

    #[test]
    fn apply_edit_exits_edit_mode_when_restoring_theme_inherit() {
        let mut app = make_app("[theme]\npreset = \"dark\"\nselected = \"reverse\"\n");
        app.section_idx = super::super::fields::SECTIONS
            .iter()
            .position(|section| *section == "theme")
            .expect("theme section should exist");
        app.field_idx = app
            .current_section_fields()
            .iter()
            .position(|field| field.key == "selected")
            .expect("theme.selected should exist");
        app.edit_state = EditState::Text {
            buffer: "<inherit>".to_string(),
            cursor: "<inherit>".chars().count(),
        };

        apply_edit(&mut app);

        assert!(matches!(app.edit_state, EditState::None));
    }

    #[test]
    fn apply_edit_keeps_clean_when_theme_already_inherits() {
        let mut app = make_app("[theme]\npreset = \"dark\"\n");
        app.section_idx = super::super::fields::SECTIONS
            .iter()
            .position(|section| *section == "theme")
            .expect("theme section should exist");
        app.field_idx = app
            .current_section_fields()
            .iter()
            .position(|field| field.key == "selected")
            .expect("theme.selected should exist");
        app.edit_state = EditState::Text {
            buffer: "<inherit>".to_string(),
            cursor: "<inherit>".chars().count(),
        };

        apply_edit(&mut app);

        assert!(!app.dirty, "no-op inherit edit should stay clean");
        assert_eq!(app.raw_toml, "[theme]\npreset = \"dark\"\n");
        assert!(matches!(app.edit_state, EditState::None));
    }

    #[test]
    fn set_error_replaces_existing_save_message() {
        let mut app = make_app("");
        app.errors
            .push(("save".to_string(), "Backup failed: old".to_string()));

        set_error(&mut app, "save", "Save failed: new".to_string());

        let save_errors: Vec<_> = app.errors.iter().filter(|(key, _)| key == "save").collect();
        assert_eq!(
            save_errors.len(),
            1,
            "save error should be replaced in-place"
        );
        assert_eq!(save_errors[0].1, "Save failed: new");
    }

    #[test]
    fn request_quit_prompts_when_dirty() {
        let mut app = make_app("[trigger]\ndelay_ms = 150\n");
        app.dirty = true;

        request_quit(&mut app);

        assert!(
            !app.should_quit,
            "dirty quit must be intercepted by a prompt"
        );
        assert_eq!(app.prompt, Some(Prompt::ConfirmQuit));
    }

    #[test]
    fn request_quit_exits_immediately_when_clean() {
        let mut app = make_app("[trigger]\ndelay_ms = 150\n");
        request_quit(&mut app);
        assert!(app.should_quit);
        assert_eq!(app.prompt, None);
    }

    #[test]
    fn confirm_quit_prompt_y_discards_and_quits() {
        let mut app = make_app("[trigger]\ndelay_ms = 150\n");
        app.dirty = true;
        app.prompt = Some(Prompt::ConfirmQuit);

        handle_prompt_key(
            &mut app,
            Prompt::ConfirmQuit,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        );

        assert!(app.should_quit);
        assert_eq!(app.prompt, None);
    }

    #[test]
    fn confirm_quit_prompt_n_cancels() {
        let mut app = make_app("[trigger]\ndelay_ms = 150\n");
        app.dirty = true;
        app.prompt = Some(Prompt::ConfirmQuit);

        handle_prompt_key(
            &mut app,
            Prompt::ConfirmQuit,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
        );

        assert!(!app.should_quit);
        assert_eq!(app.prompt, None);
    }

    #[test]
    fn slash_opens_filter_prompt_with_empty_filter() {
        let mut app = make_app("");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
        );
        assert_eq!(app.prompt, Some(Prompt::FilterInput));
        assert_eq!(app.filter.as_deref(), Some(""));
    }

    #[test]
    fn filter_prompt_collects_typed_characters() {
        let mut app = make_app("");
        app.prompt = Some(Prompt::FilterInput);
        app.filter = Some(String::new());

        for c in "render".chars() {
            handle_prompt_key(
                &mut app,
                Prompt::FilterInput,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        assert_eq!(app.filter.as_deref(), Some("render"));

        handle_prompt_key(
            &mut app,
            Prompt::FilterInput,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        assert_eq!(app.filter.as_deref(), Some("rende"));
    }

    #[test]
    fn filter_prompt_enter_commits_and_dismisses() {
        let mut app = make_app("");
        app.prompt = Some(Prompt::FilterInput);
        app.filter = Some("render".to_string());

        handle_prompt_key(
            &mut app,
            Prompt::FilterInput,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert_eq!(app.prompt, None);
        assert_eq!(app.filter.as_deref(), Some("render"));
    }

    #[test]
    fn filter_prompt_enter_with_empty_clears_filter() {
        let mut app = make_app("");
        app.prompt = Some(Prompt::FilterInput);
        app.filter = Some(String::new());

        handle_prompt_key(
            &mut app,
            Prompt::FilterInput,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert_eq!(app.prompt, None);
        assert_eq!(app.filter, None);
    }

    #[test]
    fn filter_prompt_esc_clears_filter() {
        let mut app = make_app("");
        app.prompt = Some(Prompt::FilterInput);
        app.filter = Some("render".to_string());

        handle_prompt_key(
            &mut app,
            Prompt::FilterInput,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        );
        assert_eq!(app.prompt, None);
        assert_eq!(app.filter, None);
    }

    #[test]
    fn esc_with_active_filter_clears_filter_not_quit() {
        let mut app = make_app("");
        app.filter = Some("render".to_string());

        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.should_quit, "first Esc must clear filter, not quit");
        assert_eq!(app.filter, None);
        assert_eq!(app.prompt, None);
    }

    #[test]
    fn page_down_advances_field_scroll() {
        let mut app = make_app("");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
        assert_eq!(app.field_scroll, 10);

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
        assert_eq!(app.field_scroll, 20);
    }

    #[test]
    fn page_up_saturates_at_zero() {
        let mut app = make_app("");
        app.field_scroll = 5;
        handle_key(&mut app, KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.field_scroll, 0);

        // Second PgUp from 0 stays at 0 — saturating, not wrapping.
        handle_key(&mut app, KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.field_scroll, 0);
    }

    #[test]
    fn home_resets_and_end_jumps_to_max() {
        let mut app = make_app("");
        app.field_scroll = 42;
        handle_key(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.field_scroll, 0);

        handle_key(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(app.field_scroll, u16::MAX);
    }

    #[test]
    fn p_toggles_preview_visibility() {
        let mut app = make_app("");
        assert!(app.show_preview, "preview defaults to visible");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
        );
        assert!(!app.show_preview);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
        );
        assert!(app.show_preview);
    }
}
