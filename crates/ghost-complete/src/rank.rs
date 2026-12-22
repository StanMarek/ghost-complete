//! `ghost-complete status --rank`.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use gc_config::GhostConfig;
use gc_suggest::spec_dirs::resolve_spec_dirs;
use gc_suggest::{Explained, SuggestionEngine};
use serde::Serialize;

use crate::sanitize::sanitize_for_terminal;
use crate::status::include_embedded_for_configured_dirs;

const ROWS: usize = 20;

#[derive(Serialize)]
struct Row {
    text: String,
    score: u32,
    #[serde(rename = "match")]
    matched: u32,
    accepted: u32,
    directory: u32,
    project: u32,
    global: u32,
    sequence: u32,
    failing: bool,
}

impl From<Explained> for Row {
    fn from(explained: Explained) -> Self {
        Self {
            score: explained.suggestion.score,
            text: explained.suggestion.text,
            matched: explained.matched,
            accepted: explained.accepted,
            directory: explained.learned.directory,
            project: explained.learned.project,
            global: explained.learned.global,
            sequence: explained.learned.sequence,
            failing: explained.failing,
        }
    }
}

pub fn run(config_path: Option<&Path>, buffer: &str, json: bool) -> Result<()> {
    let config = GhostConfig::load(config_path).context("failed to load config")?;
    let suggest = config.suggest;
    let engine = SuggestionEngine::new_with_embedded(
        &resolve_spec_dirs(&config.paths.spec_dirs),
        include_embedded_for_configured_dirs(&config.paths.spec_dirs),
    )?
    .with_suggest_config(
        suggest.max_results,
        suggest.providers.commands,
        suggest.max_history_results,
        suggest.providers.filesystem,
        suggest.providers.specs,
        suggest.providers.git,
        suggest.providers.js_runtime,
    )
    .with_match_mode(suggest.match_mode)
    .with_ranking(suggest.ranking);
    engine.load_now();

    let cwd = std::env::current_dir().context("no current directory")?;
    let explained = engine.explain(buffer, &cwd)?;
    let rows: Vec<Row> = explained.into_iter().take(ROWS).map(Row::from).collect();
    let mut out = std::io::stdout().lock();
    if json {
        serde_json::to_writer_pretty(&mut out, &rows)?;
        writeln!(out)?;
        return Ok(());
    }
    write_text(&mut out, &rows)
}

fn write_text(out: &mut dyn Write, rows: &[Row]) -> Result<()> {
    if rows.is_empty() {
        writeln!(out, "No suggestions.")?;
        return Ok(());
    }
    writeln!(
        out,
        "{:>6} {:>6} {:>9} {:>10} {:>8} {:>7} {:>9}  suggestion",
        "score", "match", "accepted", "directory", "project", "global", "sequence"
    )?;
    for row in rows {
        writeln!(
            out,
            "{:>6} {:>6} {:>9} {:>10} {:>8} {:>7} {:>9}  {}{}",
            row.score,
            row.matched,
            row.accepted,
            row.directory,
            row.project,
            row.global,
            row.sequence,
            sanitize_for_terminal(&row.text),
            if row.failing { "  (keeps failing)" } else { "" }
        )?;
    }
    Ok(())
}
