//! File arguments whose spec limits which files are offered, against the real
//! specs/.

use std::path::Path;

use gc_buffer::parse_command_context;
use gc_suggest::commands::CommandsProvider;
use gc_suggest::history::HistoryProvider;
use gc_suggest::types::SuggestionSource;
use gc_suggest::{SpecStore, SuggestionEngine};
use tempfile::TempDir;

/// The filesystem suggestions for `buffer` with the cursor at its end, sorted.
fn files_for(buffer: &str, cwd: &Path) -> Vec<String> {
    let specs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs");
    files_with_specs(&specs, buffer, cwd)
}

fn files_with_specs(specs: &Path, buffer: &str, cwd: &Path) -> Vec<String> {
    let engine = SuggestionEngine::with_providers(
        SpecStore::load_from_dir(specs).unwrap().store,
        HistoryProvider::from_entries(vec![]),
        CommandsProvider::from_list(vec![]),
    );
    let ctx = parse_command_context(buffer, buffer.len());
    let mut files: Vec<String> = engine
        .suggest_sync(&ctx, cwd, buffer)
        .unwrap()
        .suggestions
        .into_iter()
        .filter(|s| s.source == SuggestionSource::Filesystem)
        .map(|s| s.text)
        .collect();
    files.sort();
    files
}

fn project() -> TempDir {
    let dir = TempDir::new().unwrap();
    for file in [
        "index.js",
        "worker.mjs",
        "main.py",
        "README.md",
        "Cargo.toml",
    ] {
        std::fs::write(dir.path().join(file), "").unwrap();
    }
    std::fs::create_dir(dir.path().join("lib")).unwrap();
    std::fs::write(dir.path().join("lib/util.js"), "").unwrap();
    std::fs::write(dir.path().join("lib/notes.txt"), "").unwrap();
    dir
}

#[test]
fn node_offers_scripts_and_folders() {
    let dir = project();
    assert_eq!(
        files_for("node ", dir.path()),
        ["index.js", "lib/", "worker.mjs"]
    );
}

#[test]
fn the_filter_applies_inside_a_folder() {
    let dir = project();
    assert_eq!(files_for("node lib/", dir.path()), ["lib/util.js"]);
}

#[test]
fn python_offers_python_files() {
    let dir = project();
    assert_eq!(files_for("python3 ", dir.path()), ["lib/", "main.py"]);
}

#[test]
fn a_filter_on_an_option_argument_matches_by_name() {
    let dir = project();
    assert_eq!(
        files_for("cargo build --manifest-path ", dir.path()),
        ["Cargo.toml", "lib/"]
    );
}

#[test]
fn a_filter_next_to_a_folders_template_adds_files() {
    let dir = project();
    let specs = TempDir::new().unwrap();
    std::fs::write(
        specs.path().join("tool.json"),
        r#"{"name": "tool", "args": {"generators": [
            {"template": "folders"},
            {"template": "filepaths", "path_filter": {"extensions": ["py"]}}
        ]}}"#,
    )
    .unwrap();
    assert_eq!(
        files_with_specs(specs.path(), "tool ", dir.path()),
        ["../", "lib/", "main.py"]
    );
}

#[test]
fn a_generator_with_an_invalid_pattern_is_dropped() {
    let dir = project();
    let specs = TempDir::new().unwrap();
    std::fs::write(
        specs.path().join("tool.json"),
        r#"{"name": "tool", "args": {"generators": [
            {"template": "filepaths", "path_filter": {"matches": "("}},
            {"template": "filepaths", "path_filter": {"extensions": ["md"], "folders": false}}
        ]}}"#,
    )
    .unwrap();
    assert_eq!(
        files_with_specs(specs.path(), "tool ", dir.path()),
        ["README.md"]
    );
}
