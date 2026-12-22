//! Subcommands typed by one of their aliases, against the real specs/.

use std::path::Path;
use std::sync::LazyLock;

use gc_buffer::parse_command_context;
use gc_suggest::commands::CommandsProvider;
use gc_suggest::history::HistoryProvider;
use gc_suggest::{SpecStore, SuggestionEngine, SyncResult};

static ENGINE: LazyLock<SuggestionEngine> = LazyLock::new(|| {
    let specs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs");
    SuggestionEngine::with_providers(
        SpecStore::load_from_dir(&specs).unwrap().store,
        HistoryProvider::from_entries(vec![]),
        CommandsProvider::from_list(vec![]),
    )
});

fn complete(buffer: &str) -> SyncResult {
    let cwd = tempfile::TempDir::new().unwrap();
    let ctx = parse_command_context(buffer, buffer.len());
    ENGINE.suggest_sync(&ctx, cwd.path(), buffer).unwrap()
}

fn texts(result: &SyncResult) -> Vec<&str> {
    result.iter().map(|s| s.text.as_str()).collect()
}

/// `alias` and `canonical` must complete identically, and to something.
fn assert_same(alias: &str, canonical: &str) {
    let (a, c) = (complete(alias), complete(canonical));
    assert_eq!(texts(&a), texts(&c), "{alias:?} vs {canonical:?}");
    assert_eq!(a.script_generators.len(), c.script_generators.len());
    assert_eq!(a.provider_generators.len(), c.provider_generators.len());
    assert!(
        !a.suggestions.is_empty() || !a.script_generators.is_empty(),
        "{alias:?} offers nothing"
    );
}

#[test]
fn an_alias_resolves_like_its_subcommand() {
    assert_same("npm i ", "npm install ");
    assert_same("npm list --", "npm ls --");
    assert_same("npm run-script ", "npm run ");
    assert_same("cargo b --", "cargo build --");
    assert_same("cargo t --", "cargo test --");
    assert_same("pnpm i ", "pnpm install ");
    assert_same("pnpm -r i ", "pnpm recursive install ");
}

#[test]
fn an_aliased_subcommand_no_longer_offers_its_siblings() {
    assert!(!texts(&complete("npm i ")).contains(&"access"));
    assert!(!texts(&complete("pnpm i ")).contains(&"publish"));
}

#[test]
fn typing_an_alias_finds_the_canonical_name() {
    let result = complete("npm rb");
    let rebuild = result
        .iter()
        .find(|s| s.text == "rebuild")
        .expect("rebuild offered");
    assert!(!texts(&result).contains(&"rb"));
    assert!(rebuild
        .match_indices
        .iter()
        .all(|&i| (i as usize) < "rebuild".len()));

    // `login` shares no letters-in-order with the canonical `adduser`.
    let result = complete("npm login");
    let adduser = result.iter().find(|s| s.text == "adduser").unwrap();
    assert!(adduser.match_indices.is_empty());
}
