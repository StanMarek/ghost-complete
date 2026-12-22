use anyhow::{Context, Result};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub mod atomic_write;

use crate::sanitize::{sanitize_for_terminal, sanitize_path};

// The embedded spec archive lives in `gc-suggest` because the spec loader
// consumes the corpus in-memory (v0.12.4+, lazily zstd-decompressed
// since v0.15). Install still writes the same set to
// `~/.config/ghost-complete/specs`, so we re-export the accessor
// functions from the canonical home; `status.rs` and the install tests
// reach them through `crate::install::*` exactly as before.
pub(crate) use gc_suggest::embedded_spec_count;
// `embedded_filenames` is referenced only by the in-file test module
// (after `copy_specs` was refactored to call
// `gc_suggest::mirror::write_embedded_mirror`); a non-test `use` would
// emit an `unused_imports` warning under `-D warnings`.
#[cfg(test)]
use gc_suggest::embedded_filenames;

// Pre-v0.12.4 the runtime materialised the embedded corpus to
// `~/.cache/ghost-complete/embedded-specs/` on first start. v0.12.4+ no
// longer writes there — `purge_embedded_cache_if_present` removes the
// orphan dir on (un)install so upgraders don't keep a 25 MB stale copy
// around indefinitely.
use gc_suggest::purge_embedded_cache_if_present;

pub(crate) const ZSH_INTEGRATION: &str = include_str!("../../../shell/ghost-complete.zsh");
pub(crate) const ZSH_INIT: &str = include_str!("../../../shell/init.zsh");

const DEFAULT_CONFIG_TOML: &str = "\
# Ghost Complete configuration
# Uncomment and edit values to customize. All values shown are defaults.

# [trigger]
# auto_chars = [' ', '/', '-', '.']
# delay_ms = 150
# auto_trigger = true  # Set to false to disable all automatic triggers (manual keybinding only)

# [popup]
# max_visible = 10
# borders = false  # Set to true to enable rounded borders around the popup
# feedback_dismiss_ms = 1200  # Empty/error feedback auto-dismiss delay; 0 disables
# spinner = true  # Animate async Loading feedback in wide popups
# show_provider_errors = false  # Set true to show provider names in error feedback
# render_block_ms = 80  # Pre-paint window (ms, 0-300); 0 paints immediately, higher races fast async generators into the first frame
# min_width = 20  # Lower bound for popup width; clamped to [10, 500]
# max_width = 60  # Upper bound for popup width; clamped to [min_width, 500]
# description_box = \"off\"  # \"off\" for inline descriptions, \"side\" for wrapped adjacent box
# description_box_max_width = 60  # Max description-box width; clamped to [20, 200]
# description_box_lines = 5  # Max wrapped description lines; 0 resets to 5, above 20 clamps to 20
# description_box_debounce_ms = 80  # Description-box selection debounce; 0 disables
# preview = false  # Set true to preview files, directories and git branches in the description box
# preview_lines = 10  # Max preview lines; 0 resets to 10, above 40 clamps to 40
# preview_files = true
# preview_directories = true
# preview_branches = true
# tab_accepts_top = false  # Set true to make Tab accept the top suggestion when nothing is navigated (Fig/Kiro-style); Enter still runs the line
# wrap_navigation = false  # Set true to wrap from the last suggestion to the first and back
# icons = \"nerd\"  # \"nerd\", \"ascii\" (needs no Nerd Font), \"none\"
# ghost_text = \"off\"  # Show the rest of the line after the cursor: \"with_popup\", or \"only\" to open the popup just with the trigger key

# [suggest]
# max_results = 50
# max_history_results = 5
# generator_timeout_ms = 5000  # Per-invocation timeout (ms) for async script/git generators
# match_mode = \"fuzzy\"  # \"fuzzy\" = subsequence (gco -> git checkout); \"substring\" = contiguous (cl -> clone, not calendar); restart required

# [suggest.providers]
# commands = true
# filesystem = true
# specs = true
# git = true
# js_runtime = true  # Master kill switch for the QuickJS evaluator backing requires_js generators; restart required
# zoxide_cd = true  # Offer zoxide's directories to cd; restart required
# For commands without a spec; restart required
# cobra_probe = true  # Ask Go programs built with cobra
# clap_complete = []  # Ask these commands; they must support clap's dynamic completion
# zsh_fallback = true  # Use zsh's own completion functions

# [suggest.ranking]  # Score for using a suggestion once; restart required
# directory = 60  # In the same repository or directory
# project = 15  # In another project of the same type
# global = 30  # Anywhere
# sequence = 60  # Right after the command that ran last

# [suggest.spec_cache]
# idle_ttl_secs = 0  # Seconds idle before a parsed spec is evicted; 0 disables eviction
# sweep_interval_secs = 60  # Background sweep cadence (seconds); ignored when idle_ttl_secs = 0
# keep_warm = []  # Spec names (filename stem) that are never evicted; e.g. [\"git\", \"docker\"]
# max_resident_mb = 0  # LRU backstop in MB after TTL eviction; 0 disables

# [history]
# record = true  # Record the commands you run, on this machine only; set false to turn it off
# ignore = \"\"  # Regex of commands that are not recorded

# [paths]
# spec_dirs = []  # Additional spec source directories searched at startup (highest precedence first)

# [keybindings]  # Each value is a key name, or an array of them: accept = [\"tab\", \"ctrl+y\"]; [] unbinds
# accept = \"tab\"
# accept_and_enter = \"enter\"
# accept_common_prefix = []  # Insert the longest prefix the matching suggestions share
# accept_word = []  # Insert the next word of the selected (or top) suggestion, or of the ghost text
# accept_ghost_text = \"arrow_right\"  # Insert the ghost text
# dismiss = \"escape\"
# navigate_up = \"arrow_up\"
# navigate_down = \"arrow_down\"
# page_up = \"page_up\"
# page_down = \"page_down\"
# first = \"home\"
# last = \"end\"
# toggle_detail = []  # Show or hide the description box
# trigger = \"ctrl+/\"

[theme]
# preset = \"dark\"  # auto, dark, light, catppuccin, material-darker, tokyonight, gruvbox, nord, rose-pine, dracula, solarized
# auto_dark = \"dark\"  # Preset that \"auto\" uses on a dark terminal background
# auto_light = \"light\"  # Preset that \"auto\" uses on a light terminal background
# selected = \"reverse\"
# description = \"dim\"
# match_highlight = \"bold\"
# item_text = \"\"
# scrollbar = \"dim\"
# border = \"dim\"
# feedback_loading = \"dim\"
# feedback_empty = \"dim\"
# feedback_error = \"dim fg:#f38ba8\"
# git_modified = \"fg:3\"
# git_staged = \"fg:2\"
# git_untracked = \"fg:6\"
# git_conflicted = \"fg:1 bold\"
# danger = \"bold fg:#f38ba8\"
# ghost_text = \"dim\"

# [theme.icons]  # Replace single icons; at most 2 columns wide, \"\" leaves the icon out
# command = \">\"
# subcommand = \"+\"
# flag = \"-\"
# file_path = \".\"
# directory = \"/\"
# git_branch = \"*\"
# git_tag = \"#\"
# git_remote = \"@\"
# history = \"!\"
# env_var = \"$\"
# provider_value = \"=\"
# enum_value = \":\"

# [experimental]
# multi_terminal = false  # Set to true to enable unsupported/unknown terminals
# aws_sdk_provider = false  # Opt in to native AWS SDK completions; may make outbound AWS calls
# aws_sdk_fallback_to_cli = true  # Fall back to the aws CLI when SDK completions cannot run
# brew_search_cap = 1000  # Cap on `brew search \"\"` results before fuzzy ranking; raise for unfiltered exploration
";

pub(crate) const INIT_BEGIN: &str = "# >>> ghost-complete initialize >>>";
pub(crate) const INIT_END: &str = "# <<< ghost-complete initialize <<<";
// The block older installs appended to source the hooks script, which
// init.zsh now loads itself. install and uninstall remove it; doctor still
// checks one that is left.
pub(crate) const SHELL_BEGIN: &str = "# >>> ghost-complete shell integration >>>";
pub(crate) const SHELL_END: &str = "# <<< ghost-complete shell integration <<<";
const MANAGED_WARNING: &str =
    "# !! Contents within this block are managed by 'ghost-complete install' !!";

/// Single-quote a path for safe embedding in shell code.
/// Escapes embedded single quotes with the `'\''` idiom.
///
/// Also strips ASCII/C1 control characters (ESC, BEL, NUL, CSI, etc.) from
/// the path text before quoting. The resulting snippet is later printed to
/// the user's terminal by `print_init_block`, so a `$HOME`/config-derived
/// path containing crafted control bytes would otherwise be evaluated by
/// the terminal — single-quoting does not neutralise terminal escapes, only
/// shell metacharacters. Single-quote escaping happens after sanitisation
/// so that a legitimate single quote embedded in the path is still handled
/// correctly by the `'\''` idiom.
fn shell_safe_path(path: &Path) -> String {
    let s = sanitize_for_terminal(&path.display().to_string());
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn init_block(script_path: &Path) -> String {
    let path = shell_safe_path(script_path);
    format!(
        "{INIT_BEGIN}\n\
         {MANAGED_WARNING}\n\
         if [[ -f {path} ]]; then\n  \
         builtin source {path}\n\
         else\n  \
         echo \"ghost-complete: init script missing: \"{path} >&2\n  \
         echo \"ghost-complete: run 'ghost-complete install' to restore it\" >&2\n\
         fi\n\
         {INIT_END}"
    )
}

/// Strips a managed block delimited by `begin`..`end` markers from `content`.
/// Returns `(new_content, was_found)`.
fn remove_block(content: &str, begin: &str, end: &str) -> (String, bool) {
    let mut content = content.to_string();
    let mut found = false;

    while let Some(start_idx) = content.find(begin) {
        let Some(end_match) = content[start_idx..].find(end) else {
            break;
        };
        let end_idx = start_idx + end_match + end.len();

        let mut result = String::with_capacity(content.len());
        result.push_str(&content[..start_idx]);
        // Skip trailing newline after end marker if present
        let after = if content[end_idx..].starts_with('\n') {
            &content[end_idx + 1..]
        } else {
            &content[end_idx..]
        };
        result.push_str(after);

        content = result;
        found = true;
    }

    (content, found)
}

fn copy_specs(config_dir: &Path) -> Result<()> {
    let dest = config_dir.join("specs");
    // Delegates to `gc_suggest::mirror::write_embedded_mirror` so the
    // install path and the proxy-startup auto-refresh path stay in lock
    // step. Writing the version stamp (`.ghost-complete-version`)
    // happens inside the helper after every spec body is on disk, so a
    // crash mid-install leaves the mirror in a state that the next
    // launch detects as still stale and retries — preventing the
    // upgrade-staleness regression that motivated the auto-refresh in
    // the first place.
    let skipped =
        gc_suggest::mirror::write_embedded_mirror(&dest, gc_suggest::mirror::CURRENT_VERSION)
            .with_context(|| format!("failed to install completion specs to {}", dest.display()))?;
    println!(
        "  Installed {} completion specs to {}",
        embedded_spec_count(),
        sanitize_path(&dest)
    );
    if !skipped.is_empty() {
        println!(
            "  Skipped {} user-edited spec(s) (delete the file(s) and re-run `ghost-complete install` to overwrite): {}",
            skipped.len(),
            skipped.join(", ")
        );
    }
    Ok(())
}

fn print_init_block(init_path: &Path) {
    let indented_init = init_block(init_path).replace('\n', "\n    ");

    println!(
        "  \x1b[36m\u{2139}\x1b[0m  Add the following \x1b[1mNEAR THE TOP\x1b[0m of your shell config:\n"
    );
    println!("    \x1b[36m{indented_init}\x1b[0m\n");
}

fn post_install_summary(config_dir: &Path, wrote_zshrc: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();

    if wrote_zshrc {
        writeln!(
            out,
            "\x1b[32m\u{2713}\x1b[0m  ghost-complete installed successfully!"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "\x1b[33m\u{26a0}\x1b[0m  ghost-complete partially installed (manual .zshrc step required)"
        )
        .unwrap();
    }
    writeln!(out).unwrap();

    writeln!(out, "\x1b[1mNext steps:\x1b[0m").unwrap();
    if wrote_zshrc {
        writeln!(
            out,
            "  1. Reload your shell:     \x1b[1msource ~/.zshrc\x1b[0m"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "  1. Restart your shell after pasting the block above."
        )
        .unwrap();
    }
    writeln!(
        out,
        "  2. Verify the install:    \x1b[1mghost-complete doctor\x1b[0m"
    )
    .unwrap();
    writeln!(
        out,
        "  3. Try it:                \x1b[1mcd /tmp && git\x1b[0m\x1b[2m  (then type a space)\x1b[0m"
    )
    .unwrap();
    writeln!(
        out,
        "  4. Manual trigger:        \x1b[1mCtrl+/\x1b[0m  (if the popup doesn't appear)"
    )
    .unwrap();
    writeln!(
        out,
        "  5. Customize:             \x1b[1mghost-complete config edit\x1b[0m"
    )
    .unwrap();
    writeln!(out).unwrap();

    writeln!(out, "\x1b[1mFiles installed:\x1b[0m").unwrap();
    writeln!(
        out,
        "  Config:  {}",
        sanitize_path(&config_dir.join("config.toml"))
    )
    .unwrap();
    writeln!(
        out,
        "  Specs:   {}/  ({} completion specs)",
        sanitize_path(&config_dir.join("specs")),
        embedded_spec_count()
    )
    .unwrap();
    writeln!(out).unwrap();

    writeln!(
        out,
        "Docs: https://github.com/StanMarek/ghost-complete#readme"
    )
    .unwrap();

    out
}

/// Print a one-line report describing what the legacy-cache purge did.
/// Failure is non-fatal — the install workflow has already succeeded and a
/// leftover cache dir is annoying, not broken. We surface the error on stderr
/// so a sysadmin can investigate without blocking the user.
fn cache_purge_skip_message(cache: &Path, action: &str) -> Option<String> {
    let meta = fs::symlink_metadata(cache).ok()?;
    let reason = if meta.file_type().is_symlink() {
        "it is a symlink"
    } else if !meta.is_dir() {
        "it is not a directory"
    } else {
        return None;
    };
    Some(format!(
        "  {action} orphan embedded-spec cache at {} because {reason}",
        sanitize_path(cache)
    ))
}

fn report_cache_purge_with(
    cache_dir: impl FnOnce() -> Option<PathBuf>,
    purge_cache: impl FnOnce() -> std::io::Result<Option<PathBuf>>,
) {
    let cache = cache_dir();
    match purge_cache() {
        Ok(Some(dir)) => {
            println!(
                "  Removed orphan embedded-spec cache at {} (no longer used in v0.12.4+)",
                sanitize_path(&dir)
            );
        }
        Ok(None) => {
            if let Some(message) = cache
                .as_deref()
                .and_then(|cache| cache_purge_skip_message(cache, "Skipped"))
            {
                println!("{message}");
            }
        }
        Err(e) => {
            eprintln!("  \x1b[33mNote:\x1b[0m Could not purge orphan embedded-spec cache: {e}",);
        }
    }
}

fn install_to(zshrc_path: &Path, config_dir: &Path, dry_run: bool) -> Result<()> {
    install_to_with_cache_hooks(
        zshrc_path,
        config_dir,
        dry_run,
        gc_suggest::embedded::embedded_cache_dir,
        purge_embedded_cache_if_present,
    )
}

fn dry_run_cache_purge_message(cache: Option<PathBuf>) -> Option<String> {
    let cache = cache?;
    if let Some(message) = cache_purge_skip_message(&cache, "Would skip") {
        return Some(message);
    }
    cache.is_dir().then(|| {
        format!(
            "  Would remove orphan embedded-spec cache at {}",
            sanitize_path(&cache)
        )
    })
}

fn install_to_with_cache_hooks(
    zshrc_path: &Path,
    config_dir: &Path,
    dry_run: bool,
    cache_dir: impl FnOnce() -> Option<PathBuf>,
    purge_cache: impl FnOnce() -> std::io::Result<Option<PathBuf>>,
) -> Result<()> {
    // 1. Write zsh shell scripts
    let shell_dir = config_dir.join("shell");
    let init_path = shell_dir.join("init.zsh");
    let script_path = shell_dir.join("ghost-complete.zsh");

    if dry_run {
        println!("  Would write init script to {}", sanitize_path(&init_path));
        println!(
            "  Would write zsh integration to {}",
            sanitize_path(&script_path)
        );
        println!(
            "  Would install {} completion specs to {}",
            embedded_spec_count(),
            sanitize_path(&config_dir.join("specs"))
        );
        let config_path = config_dir.join("config.toml");
        if !config_path.exists() {
            println!(
                "  Would write default config to {}",
                sanitize_path(&config_path)
            );
        } else {
            println!("  Config already exists at {}", sanitize_path(&config_path));
        }
        if let Some(message) = dry_run_cache_purge_message(cache_dir()) {
            println!("{message}");
        }
        println!("  Would update {}\n", sanitize_path(zshrc_path));
        println!("  \x1b[36m\u{2139}\x1b[0m  The following would be added to your shell config:\n");
        print_init_block(&init_path);
        return Ok(());
    }

    fs::create_dir_all(&shell_dir)
        .with_context(|| format!("failed to create {}", shell_dir.display()))?;

    atomic_write::atomic_write_preserving_mode(&init_path, ZSH_INIT.as_bytes())
        .with_context(|| format!("failed to write {}", init_path.display()))?;
    println!("  Wrote init script to {}", sanitize_path(&init_path));

    atomic_write::atomic_write_preserving_mode(&script_path, ZSH_INTEGRATION.as_bytes())
        .with_context(|| format!("failed to write {}", script_path.display()))?;
    println!("  Wrote zsh integration to {}", sanitize_path(&script_path));

    // 1b. Copy completion specs
    copy_specs(config_dir)?;

    // 1b.1 Purge the legacy ~/.cache/ghost-complete/embedded-specs/ dir
    // if a pre-v0.12.4 binary materialised it. The runtime no longer
    // touches that path; leaving the 25 MB on disk indefinitely is
    // wasteful but not dangerous, so we never fail the install over it.
    report_cache_purge_with(cache_dir, purge_cache);

    // 1c. Write default config.toml if one doesn't exist (never clobber).
    // Uses create_new(true) so the existence check and file creation are
    // a single atomic operation — closes the TOCTOU race where two
    // concurrent `ghost-complete install` runs could clobber a config
    // written between the exists() check and the subsequent write.
    let config_path = config_dir.join("config.toml");
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&config_path)
    {
        Ok(mut file) => {
            file.write_all(DEFAULT_CONFIG_TOML.as_bytes())
                .with_context(|| format!("failed to write {}", config_path.display()))?;
            println!("  Wrote default config to {}", sanitize_path(&config_path));
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            println!("  Config already exists at {}", sanitize_path(&config_path));
        }
        Err(e) => {
            return Err(anyhow::Error::new(e))
                .with_context(|| format!("failed to create {}", config_path.display()));
        }
    }

    // 2. Read existing .zshrc (or empty)
    let existing = if zshrc_path.exists() {
        fs::read_to_string(zshrc_path)
            .with_context(|| format!("failed to read {}", zshrc_path.display()))?
    } else {
        String::new()
    };

    // 3. Backup (only on first install — preserve the original).
    // Uses create_new(true) so the existence check and file creation are
    // a single atomic operation — closes the TOCTOU race where two
    // concurrent `ghost-complete install` runs could clobber an existing
    // backup between the exists() check and the subsequent copy.
    //
    // Mode preservation: the old `fs::copy` call mirrored the source file's
    // permissions on the backup. We replicate that here explicitly — create
    // the file with a restrictive 0o600 so no other process can open a
    // half-written world-readable copy, then chmod to match the source after
    // the write completes. This preserves restrictive modes like 0o600 that
    // security-conscious users may have set on .zshrc containing secrets.
    //
    // If the parent directory is unwritable (nix-managed `~/.zshrc` symlink,
    // sealed Home Manager profile), backup creation is skipped and the
    // .zshrc-write fallback below handles the manual-instructions path.
    if zshrc_path.exists() {
        let backup = zshrc_path.with_extension("backup.ghost-complete");
        let src_perms = fs::metadata(zshrc_path)
            .with_context(|| format!("failed to stat {}", zshrc_path.display()))?
            .permissions();
        let zshrc_bytes = fs::read(zshrc_path)
            .with_context(|| format!("failed to read {}", zshrc_path.display()))?;
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&backup)
        {
            Ok(mut file) => {
                file.write_all(&zshrc_bytes)
                    .with_context(|| format!("failed to backup to {}", backup.display()))?;
                // Match fs::copy semantics: mirror the source file's mode
                // on the backup, bypassing umask.
                fs::set_permissions(&backup, src_perms).with_context(|| {
                    format!("failed to set permissions on {}", backup.display())
                })?;
                println!("  Backed up .zshrc to {}", sanitize_path(&backup));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                println!("  Backup already exists at {}", sanitize_path(&backup));
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let parent_display = backup
                    .parent()
                    .map(sanitize_path)
                    .unwrap_or_else(|| sanitize_path(&backup));
                println!("  Skipping backup (cannot write to {parent_display})");
            }
            Err(e) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("failed to backup to {}", backup.display()));
            }
        }
    }

    // 4. Strip existing managed blocks (idempotent), including the bottom
    // block older installs wrote: init.zsh loads the hooks itself now.
    let (content, _) = remove_block(&existing, INIT_BEGIN, INIT_END);
    let (content, _) = remove_block(&content, SHELL_BEGIN, SHELL_END);

    // 5. Prepend the init block.
    // We preserve user .zshrc bytes outside managed blocks byte-for-byte:
    // do NOT trim() the deduped middle, and only add a trailing newline
    // when the user's content does not already end with one. Reinstalls
    // are byte-identical to first installs because remove_block consumes
    // one trailing '\n' after each managed block, mirroring the single
    // '\n' that this code inserts between init_block and the middle.
    // See install_preserves_user_blank_lines_around_managed_blocks.
    let mut new_zshrc = String::new();
    new_zshrc.push_str(&init_block(&init_path));
    new_zshrc.push('\n');
    if !content.is_empty() {
        new_zshrc.push_str(&content);
        if !content.ends_with('\n') {
            new_zshrc.push('\n');
        }
    }

    // 6. Write .zshrc — graceful fallback if permission denied (e.g. nix-managed).
    //
    // The atomic helper wraps the underlying `io::Error` inside an
    // `anyhow::Error::context(...)` chain, so the `io::Error` lives in the
    // source chain rather than at the top. The `atomic_write::is_permission_denied`
    // helper centralises the chain walk that surfaces the original kind and
    // preserves the manual-instructions fallback path documented below.
    match atomic_write::atomic_write_preserving_mode(zshrc_path, new_zshrc.as_bytes()) {
        Ok(()) => {
            println!("  Updated {}", sanitize_path(zshrc_path));
            print!("\n{}", post_install_summary(config_dir, true));
        }
        Err(e) if atomic_write::is_permission_denied(&e) => {
            println!(
                "\n  \x1b[33m\u{26a0}  Could not write to {} (permission denied)\x1b[0m\n",
                sanitize_path(zshrc_path)
            );
            print_init_block(&init_path);
            print!("\n{}", post_install_summary(config_dir, false));
        }
        Err(e) => {
            return Err(e.context(format!("failed to write {}", zshrc_path.display())));
        }
    }
    Ok(())
}

fn uninstall_from(zshrc_path: &Path, config_dir: &Path) -> Result<()> {
    uninstall_from_with_cache_purge(
        zshrc_path,
        config_dir,
        gc_suggest::embedded::embedded_cache_dir,
        purge_embedded_cache_if_present,
    )
}

fn uninstall_from_with_cache_purge(
    zshrc_path: &Path,
    config_dir: &Path,
    cache_dir: impl FnOnce() -> Option<PathBuf>,
    purge_cache: impl FnOnce() -> std::io::Result<Option<PathBuf>>,
) -> Result<()> {
    // 1. Strip managed blocks from .zshrc
    if zshrc_path.exists() {
        let content = fs::read_to_string(zshrc_path)
            .with_context(|| format!("failed to read {}", zshrc_path.display()))?;

        let (content, found_init) = remove_block(&content, INIT_BEGIN, INIT_END);
        let (content, found_shell) = remove_block(&content, SHELL_BEGIN, SHELL_END);

        if found_init || found_shell {
            atomic_write::atomic_write_preserving_mode(zshrc_path, content.as_bytes())
                .with_context(|| format!("failed to write {}", zshrc_path.display()))?;
            println!(
                "  Removed managed blocks from {}",
                sanitize_path(zshrc_path)
            );
        } else {
            println!(
                "  No ghost-complete blocks found in {}",
                sanitize_path(zshrc_path)
            );
        }
    } else {
        println!(
            "  {} does not exist, nothing to do",
            sanitize_path(zshrc_path)
        );
    }

    // 2. Remove shell integration scripts
    for name in &[
        "init.zsh",
        "ghost-complete.zsh",
        "ghost-complete.bash",
        "ghost-complete.fish",
    ] {
        let script_path = config_dir.join("shell").join(name);
        if script_path.exists() {
            fs::remove_file(&script_path)
                .with_context(|| format!("failed to remove {}", script_path.display()))?;
            println!("  Removed {}", sanitize_path(&script_path));
        }
    }

    // 3. Clean up empty shell/ directory (best-effort)
    let shell_dir = config_dir.join("shell");
    if shell_dir.exists() {
        let _ = fs::remove_dir(&shell_dir); // only succeeds if empty
    }

    // 3b. Purge the legacy ~/.cache/ghost-complete/embedded-specs/ dir
    // if a pre-v0.12.4 binary materialised it. Same rationale as
    // install: the runtime hasn't touched it since v0.12.4 and leaving
    // 25 MB on disk after uninstall is rude.
    report_cache_purge_with(cache_dir, purge_cache);

    // 4. Note about retained files
    let specs_dir = config_dir.join("specs");
    let has_specs =
        specs_dir.exists() && fs::read_dir(&specs_dir).is_ok_and(|mut d| d.next().is_some());
    let has_config = config_dir.join("config.toml").exists();
    if has_specs || has_config {
        eprintln!();
        eprintln!("  \x1b[33mNote:\x1b[0m The following files were retained:");
        if has_specs {
            eprintln!(
                "    - {} ({} specs)",
                sanitize_path(&specs_dir),
                fs::read_dir(&specs_dir).map(|d| d.count()).unwrap_or(0)
            );
        }
        if has_config {
            eprintln!("    - {}", sanitize_path(&config_dir.join("config.toml")));
        }
        eprintln!(
            "  To remove everything: rm -rf {}",
            sanitize_path(config_dir)
        );
    }

    println!("\nghost-complete uninstalled successfully!");
    Ok(())
}

pub fn run_install(dry_run: bool) -> Result<()> {
    // Guard: refuse to install as root — creates root-owned files that break normal user's shell
    // SAFETY: libc::getuid() has no preconditions on POSIX and cannot fail.
    // It performs a single read of the real user ID from the kernel and
    // returns it. No pointer safety, no FFI lifetime concerns, no error path.
    if unsafe { libc::getuid() } == 0 {
        anyhow::bail!(
            "refusing to install as root — this would create root-owned files in your \
             home directory that break shell startup. Run without sudo."
        );
    }

    let home = dirs::home_dir().context("could not determine home directory")?;
    let zshrc = home.join(".zshrc");
    let config_dir = gc_config::config_dir().context("could not determine home directory")?;

    if dry_run {
        println!("Dry run: ghost-complete install\n");
    } else {
        println!("Installing ghost-complete...\n");
    }
    install_to(&zshrc, &config_dir, dry_run)
}

/// The zsh scripts `install` writes into `<config_dir>/shell/`.
const SHELL_SCRIPTS: [(&str, &str); 2] = [
    ("init.zsh", ZSH_INIT),
    ("ghost-complete.zsh", ZSH_INTEGRATION),
];

/// Bring the shell scripts `install` wrote under `config_dir` up to date with
/// the copies embedded in this binary, so upgrading the binary can't leave
/// old scripts behind.
///
/// Only regular files that already exist are rewritten. A missing script was
/// never installed or has been uninstalled, and a symlinked one is managed by
/// the user. Runs at proxy startup, so it reports through `tracing` only and
/// never fails.
pub(crate) fn refresh_installed_shell_scripts(config_dir: &Path) {
    let shell_dir = config_dir.join("shell");
    for (name, embedded) in SHELL_SCRIPTS {
        let path = shell_dir.join(name);
        if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file()) {
            continue;
        }
        match fs::read(&path) {
            Ok(installed) if installed == embedded.as_bytes() => continue,
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(path = %path.display(), "cannot read installed shell script: {e}");
                continue;
            }
        }
        match atomic_write::atomic_write_preserving_mode(&path, embedded.as_bytes()) {
            // `warn`, the default level, so that hand edits this reverts
            // leave a trace in the log. It fires once per upgrade.
            Ok(()) => tracing::warn!(path = %path.display(), "refreshed stale shell script"),
            Err(e) => tracing::warn!(
                path = %path.display(),
                "could not refresh stale shell script: {e:#}"
            ),
        }
    }
}

/// [`refresh_installed_shell_scripts`] on the real install. Skipped as root,
/// for the same reason `run_install` refuses root.
pub(crate) fn refresh_installed_shell_scripts_at_startup() {
    // SAFETY: getuid(2) has no preconditions and cannot fail.
    if unsafe { libc::getuid() } == 0 {
        return;
    }
    if let Some(config_dir) = gc_config::config_dir() {
        refresh_installed_shell_scripts(&config_dir);
    }
}

pub fn run_uninstall() -> Result<()> {
    let home = dirs::home_dir().context("could not determine home directory")?;
    let zshrc = home.join(".zshrc");
    let config_dir = gc_config::config_dir().context("could not determine home directory")?;

    println!("Uninstalling ghost-complete...\n");
    uninstall_from(&zshrc, &config_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_remove_block_basic() {
        let content = "before\n# >>> ghost-complete initialize >>>\nstuff\n# <<< ghost-complete initialize <<<\nafter\n";
        let (result, found) = remove_block(content, INIT_BEGIN, INIT_END);
        assert!(found);
        assert_eq!(result, "before\nafter\n");
        assert!(!result.contains("ghost-complete initialize"));
    }

    #[test]
    fn test_remove_block_not_found() {
        let content = "just some shell config\nexport FOO=bar\n";
        let (result, found) = remove_block(content, INIT_BEGIN, INIT_END);
        assert!(!found);
        assert_eq!(result, content);
    }

    #[test]
    fn test_init_block_content() {
        let path = Path::new("/some/path/init.zsh");
        let block = init_block(path);
        assert!(block.contains(INIT_BEGIN));
        assert!(block.contains(INIT_END));
        assert!(block.contains(MANAGED_WARNING));
        // Source line pointing to external script (single-quoted)
        assert!(block.contains("builtin source '/some/path/init.zsh'"));
        assert!(block.contains("-f '/some/path/init.zsh'"));
        // Missing-file warning (else branch)
        assert!(block.contains("ghost-complete: init script missing:"));
        assert!(block.contains("ghost-complete install"));
    }

    #[test]
    fn test_init_script_content() {
        // Verify the external init script has all the required detection logic
        let script = ZSH_INIT;
        assert!(script.contains("__ghost_complete_init()"));
        assert!(script.contains("unset -f __ghost_complete_init"));
        assert!(script.contains("exec ghost-complete"));
        assert!(script.contains("command -v ghost-complete"));

        // --- Structural validation: guards must be in the correct branch ---

        // Split on the else branch to get tmux vs non-tmux sections
        let tmux_marker = "if [[ -n \"$TMUX\" ]]; then";
        assert!(script.contains(tmux_marker), "missing tmux branch");
        let tmux_start = script.find(tmux_marker).unwrap();
        let else_marker = script[tmux_start..].find("\n  else\n").unwrap();
        let tmux_branch = &script[tmux_start..tmux_start + else_marker];
        let non_tmux_branch = &script[tmux_start + else_marker..];

        // tmux branch: PPID check (quoted) + GHOST_COMPLETE_PANE check
        assert!(
            tmux_branch.contains("ps -o comm= -p \"$PPID\""),
            "tmux branch must have quoted PPID check"
        );
        assert!(
            tmux_branch.contains("GHOST_COMPLETE_PANE"),
            "tmux branch must have GHOST_COMPLETE_PANE subshell guard"
        );
        assert!(
            tmux_branch.contains("$TMUX_PANE"),
            "tmux branch must compare GHOST_COMPLETE_PANE against TMUX_PANE"
        );
        // tmux branch must NOT use GHOST_COMPLETE_ACTIVE as a guard
        assert!(
            !tmux_branch.contains("[[ -n \"$GHOST_COMPLETE_ACTIVE\" ]] && return"),
            "tmux branch must not use GHOST_COMPLETE_ACTIVE as recursion guard"
        );

        // non-tmux branch: GHOST_COMPLETE_ACTIVE guard
        assert!(
            non_tmux_branch.contains("GHOST_COMPLETE_ACTIVE"),
            "non-tmux branch must use GHOST_COMPLETE_ACTIVE guard"
        );

        // tmux branch: detect outer terminal via env vars
        assert!(tmux_branch.contains("$GHOSTTY_RESOURCES_DIR"));
        assert!(tmux_branch.contains("$KITTY_WINDOW_ID"));
        assert!(tmux_branch.contains("$WEZTERM_UNIX_SOCKET"));
        assert!(tmux_branch.contains("$ALACRITTY_SOCKET"));
        assert!(tmux_branch.contains("$ITERM_SESSION_ID"));
        assert!(tmux_branch.contains("\"$TERM_PROGRAM\" == \"rio\""));
        assert!(tmux_branch.contains("\"$TERM_PROGRAM\" == \"otty\""));
        assert!(tmux_branch.contains("$ZED_TERM"));
        assert!(tmux_branch.contains("$VSCODE_IPC_HOOK_CLI"));

        // Direct terminal detection (non-tmux)
        assert!(non_tmux_branch.contains("case \"$TERM_PROGRAM\""));
        assert!(non_tmux_branch
            .contains("ghostty|otty|WezTerm|rio|iTerm.app|Apple_Terminal|zed|vscode)"));
        assert!(non_tmux_branch.contains("$ZED_TERM"));
        assert!(non_tmux_branch.contains("$VSCODE_IPC_HOOK_CLI"));

        // Ancestor-walk-based reset for inherited GHOST_COMPLETE_ACTIVE so the
        // `code .` flow still wires the proxy into VSCode's integrated terminal
        // when the env var propagated from the launching shell — while still
        // honoring the guard for subshells whose $PPID is another shell.
        assert!(
            non_tmux_branch.contains("_gc_ancestor_is_proxy"),
            "non-tmux branch must walk PPID ancestry to distinguish subshell \
             from leaked env var"
        );
        assert!(
            non_tmux_branch.contains("unset GHOST_COMPLETE_ACTIVE"),
            "non-tmux branch must reset inherited GHOST_COMPLETE_ACTIVE when \
             ancestry walk confirms leak"
        );
        // Both branches must coexist: honor the guard when the walk says
        // "descendant" (0) or "uncertain/ps failed" (2), and reset only when
        // the walk confirms the var is leaked (1).
        assert!(
            non_tmux_branch.matches("return").count() >= 2,
            "non-tmux branch must honor the guard on both 'descendant' and \
             'ps uncertain' outcomes"
        );

        // Ensure the OSC 7 encoder cannot pass ';' through unencoded — vte would
        // split the OSC param list and silently truncate the CWD.
        assert!(
            !ZSH_INTEGRATION.contains(";=/-"),
            "_gc_urlencode_path allow-list must not include URI sub-delimiters; \
             see ghost-complete.zsh _gc_urlencode_path doc and \
             osc7_roundtrip_with_semicolon_in_path test"
        );
        assert!(
            ZSH_INTEGRATION.contains("[a-zA-Z0-9._~/-])"),
            "_gc_urlencode_path must use the strict allow-list"
        );
    }

    #[test]
    fn test_zsh_integration_native_osc133_helper() {
        assert!(
            ZSH_INTEGRATION.contains("_gc_native_osc133()"),
            "zsh integration must define _gc_native_osc133 helper"
        );
        assert!(ZSH_INTEGRATION.contains("ZED_TERM"));
        assert!(ZSH_INTEGRATION.contains("VSCODE_INJECTION"));
        assert!(
            ZSH_INTEGRATION.contains("ghostty")
                || ZSH_INTEGRATION.contains("GHOSTTY_RESOURCES_DIR"),
            "helper must cover Ghostty"
        );
        assert!(
            ZSH_INTEGRATION.contains("_gc_native_osc133 || printf '\\e]7771;A"),
            "_gc_precmd must suppress OSC 7771 when terminal parses OSC 133 natively"
        );
        assert!(
            ZSH_INTEGRATION.contains("_gc_native_osc133 || printf '\\e]7771;C"),
            "_gc_preexec must suppress OSC 7771 when terminal parses OSC 133 natively"
        );
        // New native-OSC-133 terminals — match PromptDetection::Osc133 in gc-terminal.
        assert!(
            ZSH_INTEGRATION.contains("KITTY_WINDOW_ID") || ZSH_INTEGRATION.contains("kitty"),
            "_gc_native_osc133 must recognise Kitty"
        );
        assert!(
            ZSH_INTEGRATION.contains("WEZTERM_UNIX_SOCKET") || ZSH_INTEGRATION.contains("WezTerm"),
            "_gc_native_osc133 must recognise WezTerm"
        );
        assert!(
            ZSH_INTEGRATION.contains("\"rio\""),
            "_gc_native_osc133 must recognise Rio"
        );
    }

    #[test]
    fn report_buffer_is_gated_on_active() {
        // GC-private frames must not leak to terminals when the proxy is absent.
        let body = ZSH_INTEGRATION
            .split("_gc_report_buffer()")
            .nth(1)
            .expect("found _gc_report_buffer")
            .split("\n}\n")
            .next()
            .expect("found end brace");
        assert!(
            body.contains("GHOST_COMPLETE_ACTIVE"),
            "_gc_report_buffer must check $GHOST_COMPLETE_ACTIVE before emitting OSC 7772"
        );
    }

    #[test]
    fn report_env_is_gated_on_active() {
        // OSC 7773 carries an env snapshot (PATH, AWS_PROFILE, GITHUB_TOKEN, …).
        // A regression that dropped or inverted the gate would leak the frame
        // to a bare terminal — and unlike OSC 7772 (line buffer), an env frame
        // contains values the user reasonably expects never to be rendered
        // verbatim. Pin the gate the same way `report_buffer_is_gated_on_active`
        // pins the OSC 7772 gate, so a `[[ -z … ]] || return` typo or an
        // accidental gate removal fails this test loudly.
        let body = ZSH_INTEGRATION
            .split("_gc_report_env()")
            .nth(1)
            .expect("found _gc_report_env")
            .split("\n}\n")
            .next()
            .expect("found end brace");
        assert!(
            body.contains("GHOST_COMPLETE_ACTIVE"),
            "_gc_report_env must check $GHOST_COMPLETE_ACTIVE before emitting OSC 7773"
        );
    }

    #[test]
    fn test_zsh_integration_vscode_injection_not_ipc_hook() {
        // Extract just the _gc_native_osc133 helper body to avoid matching
        // the unrelated __ghost_complete_init block (which does check
        // VSCODE_IPC_HOOK_CLI). The semantic split: detection uses the IPC
        // hook (gc-terminal), suppression uses INJECTION (shell integration).
        let start = ZSH_INTEGRATION
            .find("_gc_native_osc133()")
            .expect("helper must be defined");
        let after = &ZSH_INTEGRATION[start..];
        let end = after.find("\n}").expect("helper must have closing brace");
        let helper_body = &after[..end];

        assert!(
            helper_body.contains("VSCODE_INJECTION"),
            "suppression helper must check VSCODE_INJECTION (the shell-integration signal)"
        );
        assert!(
            !helper_body.contains("VSCODE_IPC_HOOK_CLI"),
            "suppression helper must NOT check VSCODE_IPC_HOOK_CLI — that env var is for \
             detection, not suppression. Confusing the two would silently disable OSC 7771 \
             for VSCode users who have the integrated terminal open but haven't enabled \
             VSCode's shell integration."
        );
    }

    #[test]
    fn test_shell_safe_path_escapes_metacharacters() {
        // Dollar sign — would trigger variable expansion in double quotes
        let path = Path::new("/home/$USER/config/init.zsh");
        assert_eq!(shell_safe_path(path), "'/home/$USER/config/init.zsh'");

        // Backtick — would trigger command substitution in double quotes
        let path = Path::new("/home/user`whoami`/init.zsh");
        assert_eq!(shell_safe_path(path), "'/home/user`whoami`/init.zsh'");

        // Double quote — would break double-quoted embedding
        let path = Path::new("/home/us\"er/init.zsh");
        assert_eq!(shell_safe_path(path), "'/home/us\"er/init.zsh'");

        // Single quote — must be escaped with '\'' idiom
        let path = Path::new("/home/o'brien/init.zsh");
        assert_eq!(shell_safe_path(path), r"'/home/o'\''brien/init.zsh'");

        // Combined metacharacters
        let path = Path::new("/home/$(`evil'cmd\")/init.zsh");
        assert_eq!(
            shell_safe_path(path),
            r#"'/home/$(`evil'\''cmd")/init.zsh'"#
        );

        // Space in path — must be single-quoted to prevent word splitting
        let path = Path::new("/home/my user/config/init.zsh");
        assert_eq!(shell_safe_path(path), "'/home/my user/config/init.zsh'");

        // Tab in path — control character is stripped to prevent terminal
        // escape-sequence smuggling via `print_shell_blocks`, which prints
        // the rendered snippet directly to stdout.
        let path = Path::new("/home/user\t/init.zsh");
        assert_eq!(shell_safe_path(path), "'/home/user/init.zsh'");

        // Newline in path — control character is stripped to prevent both
        // terminal escape-sequence smuggling and shell command injection
        // via `$'\nrm -rf ~'`-style exploits.
        let path = Path::new("/home/user\n/init.zsh");
        assert_eq!(shell_safe_path(path), "'/home/user/init.zsh'");
    }

    #[test]
    fn test_shell_safe_path_strips_control_bytes() {
        // ESC-based CSI sequence: must be stripped before it reaches the
        // user's terminal via `print_shell_blocks`. Single-quote shell
        // escaping does NOT neutralise terminal escapes.
        let path = Path::new("/home/alice/\x1b[31mevil\x1b[0m/init.zsh");
        let quoted = shell_safe_path(path);
        assert!(
            !quoted.contains('\x1b'),
            "ESC byte must be stripped from shell snippet, got: {quoted:?}"
        );
        assert_eq!(quoted, "'/home/alice/[31mevil[0m/init.zsh'");

        // BEL (bell) character: commonly terminates OSC sequences.
        let path = Path::new("/home/\x07bob/init.zsh");
        let quoted = shell_safe_path(path);
        assert!(!quoted.contains('\x07'));
        assert_eq!(quoted, "'/home/bob/init.zsh'");

        // Sanitisation happens before single-quote escaping, so a legitimate
        // apostrophe in the path is still escaped correctly afterwards.
        let path = Path::new("/home/o'brien/\x1b[31mx/init.zsh");
        let quoted = shell_safe_path(path);
        assert!(!quoted.contains('\x1b'));
        assert_eq!(quoted, r"'/home/o'\''brien/[31mx/init.zsh'");
    }

    #[test]
    fn test_printed_init_block_sanitizes_paths() {
        // End-to-end: a `$HOME`/config-derived path containing ESC or BEL
        // bytes must not appear verbatim in the snippet `print_init_block`
        // prints.
        let init = Path::new("/home/\x1b[31mbad/\x07evil/init.zsh");

        let rendered_init = init_block(init);

        assert!(
            !rendered_init.contains('\x1b') && !rendered_init.contains('\x07'),
            "init_block must strip ESC and BEL: {rendered_init:?}"
        );
        // Printable surroundings remain (literal `[31m` / `bad` survive).
        assert!(rendered_init.contains("[31mbad/evil/init.zsh"));
    }

    #[test]
    fn test_init_block_metacharacters_safe() {
        let path = Path::new("/home/$(rm -rf /)/config/ghost-complete/init.zsh");
        let block = init_block(path);
        // Must be single-quoted — no shell expansion possible
        assert!(block.contains("'/home/$(rm -rf /)/config/ghost-complete/init.zsh'"));
        // Must NOT contain the path inside double quotes (would allow expansion)
        assert!(!block.contains("\"$(rm -rf /)\""));
        // The echo line must close double quotes BEFORE the single-quoted path
        assert!(
            block.contains(
                r#"echo "ghost-complete: init script missing: "'/home/$(rm -rf /)/config/ghost-complete/init.zsh'"#
            ),
            "echo line must not embed single-quoted path inside double quotes:\n{}",
            block
        );
    }

    #[test]
    fn test_install_creates_files() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        install_to(&zshrc, &config, false).unwrap();

        // .zshrc should exist with the init block only: init.zsh loads the
        // hooks script itself.
        let content = fs::read_to_string(&zshrc).unwrap();
        assert!(content.contains(INIT_BEGIN));
        assert!(content.contains(INIT_END));
        assert!(!content.contains(SHELL_BEGIN));
        assert!(!content.contains(SHELL_END));
        // Init script should be written and sourced
        let init_script = config.join("shell/init.zsh");
        assert!(init_script.exists());
        let init_content = fs::read_to_string(&init_script).unwrap();
        assert_eq!(init_content, ZSH_INIT);
        let expected_init_source = format!("builtin source {}", shell_safe_path(&init_script));
        assert!(
            content.contains(&expected_init_source),
            "init source path mismatch: .zshrc does not contain '{}'",
            expected_init_source
        );

        // The hooks script is written next to init.zsh, which sources it;
        // .zshrc doesn't.
        let script = config.join("shell/ghost-complete.zsh");
        assert!(script.exists());
        let script_content = fs::read_to_string(&script).unwrap();
        assert_eq!(script_content, ZSH_INTEGRATION);
        assert!(
            !content.contains("ghost-complete.zsh"),
            ".zshrc must not source the hooks script:\n{content}"
        );

        // Bash/fish are not deployed
        assert!(!config.join("shell/ghost-complete.bash").exists());
        assert!(!config.join("shell/ghost-complete.fish").exists());
    }

    #[test]
    fn test_install_no_existing_zshrc() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        // .zshrc doesn't exist yet
        assert!(!zshrc.exists());
        install_to(&zshrc, &config, false).unwrap();

        let content = fs::read_to_string(&zshrc).unwrap();
        assert!(content.contains(INIT_BEGIN));
        assert!(!content.contains(SHELL_BEGIN));
    }

    #[test]
    fn test_install_preserves_existing_content() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        let existing = "export PATH=\"/usr/local/bin:$PATH\"\nalias ll='ls -la'\n";
        fs::write(&zshrc, existing).unwrap();

        install_to(&zshrc, &config, false).unwrap();

        let content = fs::read_to_string(&zshrc).unwrap();
        assert!(content.contains("export PATH=\"/usr/local/bin:$PATH\""));
        assert!(content.contains("alias ll='ls -la'"));
        assert!(content.contains(INIT_BEGIN));
        assert!(!content.contains(SHELL_BEGIN));

        // Init block should be before user content, which ends the file
        let init_pos = content.find(INIT_BEGIN).unwrap();
        let user_pos = content.find("export PATH").unwrap();
        assert!(init_pos < user_pos);
        assert!(content.ends_with(existing));
    }

    #[test]
    fn install_preserves_user_blank_lines_around_managed_blocks() {
        let tmp = TempDir::new().unwrap();
        let zshrc = tmp.path().join(".zshrc");
        let user_content = "\n\n# top comment\n\nalias g=git\n\n\n# bottom comment\n\n";
        fs::write(&zshrc, user_content).unwrap();

        let cfg_dir = tmp.path().join(".config/ghost-complete");
        fs::create_dir_all(&cfg_dir).unwrap();

        install_to(&zshrc, &cfg_dir, false).expect("install");

        let after = fs::read_to_string(&zshrc).unwrap();

        let after_init_end =
            after.find(INIT_END).expect("init end marker present") + INIT_END.len();
        let user_region = &after[after_init_end..];
        assert!(
            user_region.contains("# top comment")
                && user_region.contains("alias g=git")
                && user_region.contains("# bottom comment"),
            "user content survived in middle region:\n{user_region}",
        );

        // The user's leading and trailing blank lines must survive verbatim.
        // `.trim()` on user content destroyed them on first install AND on
        // every reinstall. Look for the original "\n\n# top comment" and
        // "# bottom comment\n\n" framing inside the middle region.
        assert!(
            user_region.contains("\n\n# top comment"),
            "leading blank line before user content lost:\n{user_region:?}",
        );
        assert!(
            user_region.contains("# bottom comment\n\n"),
            "trailing blank line after user content lost:\n{user_region:?}",
        );

        // Reinstall should not accumulate blank lines around the managed blocks.
        install_to(&zshrc, &cfg_dir, false).expect("reinstall");
        let after2 = fs::read_to_string(&zshrc).unwrap();
        let triple_blank = after2.matches("\n\n\n").count();
        let original_triple = after.matches("\n\n\n").count();
        assert!(
            triple_blank <= original_triple + 1,
            "reinstall accumulated blank lines: original={original_triple}, after={triple_blank}",
        );
    }

    #[test]
    fn test_idempotency() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        let existing = "export FOO=bar\n";
        fs::write(&zshrc, existing).unwrap();

        install_to(&zshrc, &config, false).unwrap();
        let first = fs::read_to_string(&zshrc).unwrap();

        install_to(&zshrc, &config, false).unwrap();
        let second = fs::read_to_string(&zshrc).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn install_removes_the_bottom_block_of_an_older_install() {
        // Older installs also sourced ghost-complete.zsh from a block at the
        // bottom of .zshrc. Reinstalling leaves exactly what a fresh install
        // writes.
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("config");
        let user = "export FOO=bar\n\nalias g=git\n";

        let fresh = dir.path().join("fresh.zshrc");
        fs::write(&fresh, user).unwrap();
        install_to(&fresh, &config, false).unwrap();

        let upgraded = dir.path().join("upgraded.zshrc");
        let script = config.join("shell/ghost-complete.zsh");
        fs::write(
            &upgraded,
            format!(
                "{}\n{user}{SHELL_BEGIN}\n{MANAGED_WARNING}\nsource {}\n{SHELL_END}\n",
                init_block(&config.join("shell/init.zsh")),
                shell_safe_path(&script),
            ),
        )
        .unwrap();
        install_to(&upgraded, &config, false).unwrap();

        assert_eq!(
            fs::read_to_string(&upgraded).unwrap(),
            fs::read_to_string(&fresh).unwrap()
        );
    }

    #[test]
    fn test_uninstall_removes_blocks() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        let existing = "export FOO=bar\n";
        fs::write(&zshrc, existing).unwrap();

        // Install, add the bottom block an older install wrote, uninstall
        install_to(&zshrc, &config, false).unwrap();
        let mut content = fs::read_to_string(&zshrc).unwrap();
        content.push_str(&format!(
            "{SHELL_BEGIN}\nsource '/old/ghost-complete.zsh'\n{SHELL_END}\n"
        ));
        fs::write(&zshrc, content).unwrap();
        uninstall_from(&zshrc, &config).unwrap();

        // Blocks should be gone
        let content = fs::read_to_string(&zshrc).unwrap();
        assert!(!content.contains(INIT_BEGIN));
        assert!(!content.contains(SHELL_BEGIN));
        assert!(content.contains("export FOO=bar"));

        // Shell scripts should be removed
        assert!(!config.join("shell/init.zsh").exists());
        assert!(!config.join("shell/ghost-complete.zsh").exists());
    }

    #[test]
    fn test_uninstall_purges_legacy_embedded_cache() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");
        let legacy_cache = dir.path().join("legacy-embedded-specs");
        fs::write(&zshrc, "export FOO=bar\n").unwrap();
        fs::create_dir_all(&legacy_cache).unwrap();
        fs::write(legacy_cache.join("canary.json"), "{}").unwrap();

        uninstall_from_with_cache_purge(
            &zshrc,
            &config,
            || Some(legacy_cache.clone()),
            || gc_suggest::embedded::purge_embedded_cache_at(&legacy_cache),
        )
        .unwrap();

        assert!(
            !legacy_cache.exists(),
            "uninstall must purge the legacy embedded cache"
        );
    }

    #[test]
    fn test_install_creates_backup() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        let existing = "export ORIGINAL=true\n";
        fs::write(&zshrc, existing).unwrap();

        install_to(&zshrc, &config, false).unwrap();

        // with_extension replaces .zshrc extension
        let backup = zshrc.with_extension("backup.ghost-complete");
        let backup_content = fs::read_to_string(&backup).unwrap();
        assert_eq!(backup_content, existing);
    }

    #[test]
    fn test_install_backup_preserves_source_mode() {
        // Regression for the install.rs TOCTOU fix: when fs::copy was replaced
        // with OpenOptions::create_new(true), mode preservation was silently
        // dropped and a 0o600 source .zshrc would be backed up as 0o644 (or
        // whatever the umask left), exposing shell secrets to other users.
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        fs::write(&zshrc, "export SECRET_TOKEN=hunter2\n").unwrap();
        // Restrict to owner-only, like a security-conscious user might.
        fs::set_permissions(&zshrc, fs::Permissions::from_mode(0o600)).unwrap();

        install_to(&zshrc, &config, false).unwrap();

        let backup = zshrc.with_extension("backup.ghost-complete");
        let backup_mode = fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            backup_mode, 0o600,
            "backup must preserve source mode — got {backup_mode:o}, expected 600"
        );
    }

    #[test]
    fn test_install_creates_default_config() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        install_to(&zshrc, &config, false).unwrap();

        let config_path = config.join("config.toml");
        assert!(config_path.exists());
        let content = fs::read_to_string(&config_path).unwrap();
        assert!(content.contains("[keybindings]"));
        assert!(content.contains("[trigger]"));
        assert!(content.contains("[popup]"));
        assert!(content.contains("[theme]"));
        assert!(content.contains("# min_width = 20"));
        assert!(content.contains("# max_width = 60"));
        assert!(content.contains("# description_box = \"off\""));
        assert!(content.contains("# description_box_max_width = 60"));
        assert!(content.contains("# description_box_lines = 5"));
        assert!(content.contains("# description_box_debounce_ms = 80"));
        // Should parse as valid TOML config (all theme fields are commented out)
        let parsed: gc_config::GhostConfig = toml::from_str(&content).unwrap();
        assert_eq!(parsed.keybindings.accept, "tab".into());
        // Commented-out theme overrides leave the fields as None (inherit preset).
        assert_eq!(parsed.theme.selected, None);
        assert_eq!(parsed.theme.description, None);
    }

    #[test]
    fn test_install_does_not_clobber_existing_config() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        fs::create_dir_all(&config).unwrap();
        let config_path = config.join("config.toml");
        let custom = "[keybindings]\naccept = \"enter\"\n";
        fs::write(&config_path, custom).unwrap();

        install_to(&zshrc, &config, false).unwrap();

        let content = fs::read_to_string(&config_path).unwrap();
        assert_eq!(content, custom);
    }

    #[test]
    fn test_copy_embedded_specs() {
        let config_dir = TempDir::new().unwrap();

        copy_specs(config_dir.path()).unwrap();

        let dest = config_dir.path().join("specs");
        assert!(dest.exists());

        // All embedded specs should be written
        for name in embedded_filenames() {
            assert!(
                dest.join(name).exists(),
                "expected spec {name} to be installed"
            );
        }
        // Spec count + 1 version-stamp file (`.ghost-complete-version`)
        // written by `gc_suggest::mirror::write_embedded_mirror`.
        assert_eq!(
            fs::read_dir(&dest).unwrap().count(),
            embedded_spec_count() + 1,
            "spec count mismatch (expected {} specs + 1 version stamp)",
            embedded_spec_count()
        );
        // Stamp file must be present and carry the current binary version.
        // The v2 stamp format is `ghost-complete-mirror v2\n<version>\n<hash>  <filename>\n...`
        // so we check that the version appears as the second line.
        let stamp_path = dest.join(gc_suggest::mirror::STAMP_FILENAME);
        assert!(stamp_path.is_file(), "version stamp must be written");
        let stamp_body = fs::read_to_string(&stamp_path).unwrap();
        let mut lines = stamp_body.lines();
        assert_eq!(
            lines.next(),
            Some("ghost-complete-mirror v2"),
            "v2 stamp must begin with the magic header"
        );
        assert_eq!(
            lines.next(),
            Some(gc_suggest::mirror::CURRENT_VERSION),
            "stamp must record the current binary version"
        );
        // Subsequent lines are per-file hashes; at least one must
        // exist (we just wrote the whole embedded corpus).
        assert!(
            lines.next().is_some(),
            "v2 stamp must record at least one per-file hash"
        );

        // Installed specs are written pretty-printed so users can diff
        // and hand-edit them. The build-time minifier strips newlines
        // entirely; a pretty-printed file MUST contain at least one
        // newline. Pick a representative spec to assert on.
        let installed = fs::read_to_string(dest.join("git.json")).unwrap();
        assert!(
            installed.contains('\n'),
            "installed git.json should be pretty-printed, got minified single-line JSON"
        );
        assert!(
            installed.trim_start().starts_with('{'),
            "installed git.json should still be valid JSON"
        );
    }

    #[test]
    fn test_install_readonly_zshrc_succeeds() {
        use std::os::unix::fs::PermissionsExt;

        // Exercises the full first-install PermissionDenied path: parent
        // dir is read-only, so backup creation fails-fast with
        // PermissionDenied (tolerated, no backup made), then the .zshrc
        // atomic_write also hits PermissionDenied and the graceful
        // manual-instructions fallback runs. .zshrc must remain untouched
        // and the install must succeed.
        //
        // The atomic helper writes via `NamedTempFile::new_in(parent)` +
        // `rename(2)`, which on macOS succeeds even when only the target
        // file is read-only — the rename inherits the parent dir's perms,
        // not the target's. So we make .zshrc live in its own subdir and
        // chmod just that dir to 0o555, leaving config (which lives
        // elsewhere) writable.
        let dir = TempDir::new().unwrap();
        let zshrc_dir = dir.path().join("home");
        let config = dir.path().join("config");
        fs::create_dir_all(&zshrc_dir).unwrap();
        let zshrc = zshrc_dir.join(".zshrc");
        let original = "export FOO=bar\n";
        fs::write(&zshrc, original).unwrap();
        fs::set_permissions(&zshrc_dir, fs::Permissions::from_mode(0o555)).unwrap();

        // Install should succeed (graceful fallback, not error)
        let result = install_to(&zshrc, &config, false);

        // Restore perms before any assertion-driven panic so TempDir
        // cleanup can recurse into zshrc_dir.
        fs::set_permissions(&zshrc_dir, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            result.is_ok(),
            "install must take graceful fallback, got: {result:?}"
        );

        // File deployments to a writable directory should still have happened
        assert!(config.join("shell/init.zsh").exists());
        assert!(config.join("shell/ghost-complete.zsh").exists());
        assert!(config.join("specs").exists());

        // .zshrc content must be untouched — proof the fallback path ran
        // instead of silently rewriting the file. A regression that
        // simplified the chain walk would surface here as either an Err
        // (test fails on .is_ok()) or a modified .zshrc.
        assert_eq!(
            fs::read_to_string(&zshrc).unwrap(),
            original,
            "fallback path must leave .zshrc untouched"
        );

        // No backup should have been created — backup creation was
        // skipped (not silently succeeded) when the parent dir is
        // unwritable.
        assert!(
            !zshrc.with_extension("backup.ghost-complete").exists(),
            "no backup should be created when parent dir is unwritable"
        );
    }

    #[test]
    fn test_install_dry_run_no_writes() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        install_to(&zshrc, &config, true).unwrap();

        // Nothing should have been created
        assert!(!zshrc.exists());
        assert!(!config.exists());
    }

    #[test]
    fn test_install_purges_legacy_embedded_cache() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");
        let legacy_cache = dir.path().join("legacy-embedded-specs");
        fs::create_dir_all(&legacy_cache).unwrap();
        fs::write(legacy_cache.join("canary.json"), "{}").unwrap();

        install_to_with_cache_hooks(
            &zshrc,
            &config,
            false,
            || Some(legacy_cache.clone()),
            || gc_suggest::embedded::purge_embedded_cache_at(&legacy_cache),
        )
        .unwrap();

        assert!(
            !legacy_cache.exists(),
            "non-dry-run install must purge the legacy embedded cache"
        );
    }

    #[test]
    fn test_install_dry_run_reports_legacy_cache_without_purging() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");
        let legacy_cache = dir.path().join("legacy-embedded-specs");
        fs::create_dir_all(&legacy_cache).unwrap();
        let canary = legacy_cache.join("canary.json");
        fs::write(&canary, "{}").unwrap();

        let message = dry_run_cache_purge_message(Some(legacy_cache.clone()))
            .expect("dry-run should report an existing legacy cache directory");
        assert!(message.contains("Would remove orphan embedded-spec cache"));
        assert!(message.contains(&legacy_cache.display().to_string()));

        install_to_with_cache_hooks(
            &zshrc,
            &config,
            true,
            || Some(legacy_cache.clone()),
            || panic!("dry-run install must not purge the legacy embedded cache"),
        )
        .unwrap();

        assert!(
            canary.exists(),
            "dry-run install must leave the cache intact"
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_install_dry_run_reports_symlink_cache_without_purging() {
        let dir = TempDir::new().unwrap();
        let real_cache = dir.path().join("real-embedded-specs");
        fs::create_dir_all(&real_cache).unwrap();
        let canary = real_cache.join("canary.json");
        fs::write(&canary, "{}").unwrap();

        let legacy_cache = dir.path().join("legacy-embedded-specs");
        std::os::unix::fs::symlink(&real_cache, &legacy_cache).unwrap();

        let message = dry_run_cache_purge_message(Some(legacy_cache.clone()))
            .expect("dry-run should report a symlink legacy cache path");
        assert!(message.contains("Would skip orphan embedded-spec cache"));
        assert!(message.contains("because it is a symlink"));
        assert!(message.contains(&legacy_cache.display().to_string()));

        assert!(
            canary.exists(),
            "dry-run must not remove the symlink target"
        );
        let after = fs::symlink_metadata(&legacy_cache).unwrap();
        assert!(after.file_type().is_symlink());
    }

    #[test]
    fn test_install_dry_run_existing_files_untouched() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        let existing = "export FOO=bar\n";
        fs::write(&zshrc, existing).unwrap();

        fs::create_dir_all(&config).unwrap();
        let config_path = config.join("config.toml");
        let custom_config = "[keybindings]\naccept = \"enter\"\n";
        fs::write(&config_path, custom_config).unwrap();

        install_to(&zshrc, &config, true).unwrap();

        // .zshrc should be unchanged
        assert_eq!(fs::read_to_string(&zshrc).unwrap(), existing);
        // config should be unchanged
        assert_eq!(fs::read_to_string(&config_path).unwrap(), custom_config);
        // No shell scripts should have been created
        assert!(!config.join("shell").exists());
    }

    #[test]
    fn test_backup_not_overwritten_on_reinstall() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        let original = "export ORIGINAL=true\n";
        fs::write(&zshrc, original).unwrap();

        // First install — creates backup with original content
        install_to(&zshrc, &config, false).unwrap();
        let backup = zshrc.with_extension("backup.ghost-complete");
        assert!(backup.exists());
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);

        // Second install — backup should NOT be overwritten
        install_to(&zshrc, &config, false).unwrap();
        assert_eq!(
            fs::read_to_string(&backup).unwrap(),
            original,
            "backup was overwritten on second install — original content lost"
        );
    }

    #[test]
    fn test_uninstall_prints_retained_files_note() {
        let dir = TempDir::new().unwrap();
        let zshrc = dir.path().join(".zshrc");
        let config = dir.path().join("config");

        fs::write(&zshrc, "export FOO=bar\n").unwrap();
        install_to(&zshrc, &config, false).unwrap();

        // After install, specs and config should exist
        assert!(config.join("specs").exists());
        assert!(config.join("config.toml").exists());

        // Uninstall — should succeed and leave specs/config behind
        uninstall_from(&zshrc, &config).unwrap();

        // Specs and config should still be there (retained)
        assert!(config.join("specs").exists());
        assert!(config.join("config.toml").exists());
    }

    #[test]
    fn test_post_install_summary_contains_all_sections() {
        // Use a distinctive directory so we can also assert the helper
        // interpolates `config_dir` into the rendered paths rather than
        // hardcoding them.
        let config_dir = Path::new("/tmp/gc-test-xyz");
        let summary = post_install_summary(config_dir, true);
        for token in [
            "ghost-complete installed successfully",
            "doctor",
            "Ctrl+/",
            "config edit",
            "git",
            "config.toml",
            "specs",
            "source ~/.zshrc",
            "/tmp/gc-test-xyz/config.toml",
            "/tmp/gc-test-xyz/specs",
        ] {
            assert!(
                summary.contains(token),
                "missing token: {token}\n--- summary ---\n{summary}"
            );
        }
        let count_token = format!("({} completion specs)", embedded_spec_count());
        assert!(
            summary.contains(&count_token),
            "missing spec count `{count_token}`\n--- summary ---\n{summary}"
        );
    }

    #[test]
    fn test_post_install_summary_manual_fallback_omits_source_zshrc() {
        let summary = post_install_summary(Path::new("/tmp/cfg"), false);
        assert!(summary.contains("after pasting the block above"));
        assert!(
            !summary.contains("source ~/.zshrc"),
            "manual-fallback summary must not instruct user to source a file \
             they didn't write to:\n{summary}"
        );
        // Headline must reflect the partial-install state — a green-check
        // "installed successfully" headline would contradict the prior
        // permission-denied warning the user just saw on screen.
        assert!(
            summary.contains("partially installed"),
            "manual-fallback headline must signal the degraded state:\n{summary}"
        );
        assert!(
            !summary.contains("installed successfully"),
            "manual-fallback summary must not claim success:\n{summary}"
        );
    }

    #[test]
    fn report_env_respects_per_value_and_total_budgets() {
        assert!(
            ZSH_INTEGRATION.contains("_GC_ENV_TOTAL_BUDGET"),
            "_gc_report_env must declare a total byte budget"
        );
        assert!(
            ZSH_INTEGRATION.contains("_GC_ENV_PER_VALUE_CAP"),
            "_gc_report_env must declare a per-value cap"
        );
    }

    #[test]
    fn test_post_install_summary_uses_sanitized_paths() {
        // Pin the sanitization invariant. We can't blanket-assert
        // `!contains('\x1b')` because the helper intentionally emits ANSI
        // sigils (green check, bolds, dim placeholder); instead pin both
        // directions — the path's raw sequence is gone, the sanitised form
        // is present.
        let hostile = Path::new("/tmp/\x1b[31mevil");
        let summary = post_install_summary(hostile, true);
        assert!(
            summary.contains("/tmp/[31mevil"),
            "expected sanitised hostile path in summary: {summary:?}"
        );
        assert!(
            !summary.contains("\x1b[31m"),
            "raw ESC sequence from hostile path leaked: {summary:?}"
        );
    }

    #[test]
    fn zle_install_hook_emits_diagnostic_on_non_user_widget() {
        assert!(
            ZSH_INTEGRATION.contains("7774;zle_hook_disabled"),
            "_gc_install_zle_hook must emit OSC 7774 zle_hook_disabled when bailing on a non-user widget"
        );
    }

    #[test]
    fn install_zshrc_write_is_atomic_visible_state() {
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join(".zshrc");
        std::fs::write(&target, b"original\n").unwrap();
        atomic_write::atomic_write_preserving_mode(&target, b"new\n").unwrap();
        let content = std::fs::read_to_string(&target).unwrap();
        assert_eq!(content, "new\n");
        let entries: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
        assert_eq!(entries.len(), 1);
    }
}

#[cfg(test)]
mod drift_tests {
    use super::DEFAULT_CONFIG_TOML;
    use gc_config::all_field_paths;

    #[test]
    fn install_template_contains_every_schema_field() {
        let mut missing = Vec::new();
        for path in all_field_paths() {
            let (_section, key) = path.rsplit_once('.').expect("dotted path");
            // Field is "present" if its bare key appears in the template
            // (commented-out lines count — the template is documentation).
            if !DEFAULT_CONFIG_TOML.contains(key) {
                missing.push(path);
            }
        }
        assert!(
            missing.is_empty(),
            "install template missing keys: {:#?}",
            missing,
        );
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::{refresh_installed_shell_scripts, ZSH_INIT, ZSH_INTEGRATION};
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    const STALE: &str = "# installed by an older ghost-complete\n";

    fn shell_dir(config_dir: &Path) -> std::path::PathBuf {
        let dir = config_dir.join("shell");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn stale_installed_scripts_are_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let shell = shell_dir(tmp.path());
        fs::write(shell.join("init.zsh"), STALE).unwrap();
        fs::write(shell.join("ghost-complete.zsh"), STALE).unwrap();

        refresh_installed_shell_scripts(tmp.path());

        assert_eq!(
            fs::read_to_string(shell.join("init.zsh")).unwrap(),
            ZSH_INIT
        );
        assert_eq!(
            fs::read_to_string(shell.join("ghost-complete.zsh")).unwrap(),
            ZSH_INTEGRATION
        );
    }

    #[test]
    fn current_installed_script_is_not_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let init = shell_dir(tmp.path()).join("init.zsh");
        fs::write(&init, ZSH_INIT).unwrap();
        let inode = fs::metadata(&init).unwrap().ino();

        refresh_installed_shell_scripts(tmp.path());

        // A rewrite renames a fresh file into place, which changes the inode.
        assert_eq!(fs::metadata(&init).unwrap().ino(), inode);
    }

    /// Absent scripts mean "not installed" (never installed, or uninstalled),
    /// which a repair must not undo.
    #[test]
    fn missing_scripts_are_not_created() {
        let tmp = tempfile::tempdir().unwrap();
        refresh_installed_shell_scripts(tmp.path());
        assert!(!tmp.path().join("shell").exists());

        let shell = shell_dir(tmp.path());
        fs::write(shell.join("init.zsh"), STALE).unwrap();
        refresh_installed_shell_scripts(tmp.path());
        assert!(!shell.join("ghost-complete.zsh").exists());
    }

    #[test]
    fn rewritten_script_keeps_its_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let init = shell_dir(tmp.path()).join("init.zsh");
        fs::write(&init, STALE).unwrap();
        fs::set_permissions(&init, fs::Permissions::from_mode(0o600)).unwrap();

        refresh_installed_shell_scripts(tmp.path());

        assert_eq!(fs::read_to_string(&init).unwrap(), ZSH_INIT);
        assert_eq!(
            fs::metadata(&init).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// A symlinked script is managed by the user (a dotfiles repo, say).
    /// Rewriting it would replace their link with a plain file.
    #[test]
    fn symlinked_script_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("dotfiles-init.zsh");
        fs::write(&target, STALE).unwrap();
        let init = shell_dir(tmp.path()).join("init.zsh");
        std::os::unix::fs::symlink(&target, &init).unwrap();

        refresh_installed_shell_scripts(tmp.path());

        assert!(fs::symlink_metadata(&init)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), STALE);
    }

    /// The repair runs on every proxy start; a failed write must not take
    /// startup down with it.
    #[test]
    fn unwritable_shell_dir_is_tolerated() {
        let tmp = tempfile::tempdir().unwrap();
        let shell = shell_dir(tmp.path());
        let init = shell.join("init.zsh");
        fs::write(&init, STALE).unwrap();
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o555)).unwrap();

        refresh_installed_shell_scripts(tmp.path());

        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(fs::read_to_string(&init).unwrap(), STALE);
    }
}
