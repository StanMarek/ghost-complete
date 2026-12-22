//! Completion behind wrappers (`sudo`, `time`, `nohup`) and `NAME=value`
//! prefixes, against the real specs/.

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use gc_buffer::parse_command_context;
use gc_suggest::commands::CommandsProvider;
use gc_suggest::history::HistoryProvider;
use gc_suggest::types::SuggestionSource;
use gc_suggest::{SpecStore, SuggestionEngine, SyncResult};

fn engine(specs: &Path) -> SuggestionEngine {
    let aliases = [
        ("g", vec!["git"]),
        ("s", vec!["sudo", "-n"]),
        ("gd", vec!["GIT_PAGER=cat", "git"]),
    ];
    SuggestionEngine::with_providers(
        SpecStore::load_from_dir(specs).unwrap().store,
        HistoryProvider::from_entries(vec![]),
        CommandsProvider::from_list(vec!["git".into(), "gizmo".into()]),
    )
    .with_aliases(HashMap::from_iter(aliases.map(|(name, words)| {
        (
            name.to_string(),
            words.into_iter().map(String::from).collect(),
        )
    })))
}

static ENGINE: LazyLock<SuggestionEngine> =
    LazyLock::new(|| engine(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs")));

fn complete(buffer: &str) -> SyncResult {
    let cwd = tempfile::TempDir::new().unwrap();
    let ctx = parse_command_context(buffer, buffer.len());
    ENGINE.suggest_sync(&ctx, cwd.path(), buffer).unwrap()
}

fn texts(buffer: &str) -> Vec<String> {
    complete(buffer)
        .suggestions
        .into_iter()
        .map(|s| s.text)
        .collect()
}

fn commands(buffer: &str) -> Vec<String> {
    complete(buffer)
        .suggestions
        .into_iter()
        .filter(|s| s.source == SuggestionSource::Commands)
        .map(|s| s.text)
        .collect()
}

#[test]
fn a_wrapped_command_completes_like_the_bare_one() {
    let bare = complete("git checkout ");
    assert_eq!(bare.git_generators.len(), 2);
    for prefix in [
        "FOO=1 ",
        "sudo ",
        "sudo -u root ",
        "sudo FOO=1 ",
        "sudo -- ",
        "env FOO=1 BAR=2 ",
        "env ",
        "time ",
        "nohup ",
        "nice -n 10 ",
        "timeout 5s ",
        "caffeinate -t 60 ",
        "command ",
        "xargs -n 1 ",
        "repeat 3 ",
        "FOO=1 sudo time nice ",
        "aws-vault exec prod -- ",
        "docker exec web ",
    ] {
        let buffer = format!("{prefix}git checkout ");
        let wrapped = complete(&buffer);
        assert_eq!(wrapped.git_generators, bare.git_generators, "{buffer:?}");
        assert_eq!(texts(&buffer), texts("git checkout "), "{buffer:?}");
    }
}

#[test]
fn a_wrapped_subcommand_prefix_completes() {
    assert_eq!(texts("time cargo b"), texts("cargo b"));
    assert!(texts("time cargo b").contains(&"build".to_string()));
    assert_eq!(texts("sudo git push --"), texts("git push --"));
}

#[test]
fn shell_aliases_expand_behind_a_wrapper() {
    let bare = texts("git checkout --");
    assert_eq!(texts("sudo g checkout --"), bare);
    assert_eq!(texts("s g checkout --"), bare);
    assert_eq!(texts("gd checkout --"), bare);
}

#[test]
fn the_wrapped_command_word_offers_commands() {
    for buffer in ["sudo gi", "sudo -u root gi", "env A=1 gi", "nohup gi"] {
        assert_eq!(commands(buffer), ["git", "gizmo"], "{buffer:?}");
    }
    assert!(texts("sudo ").contains(&"--user".to_string()));
    assert_eq!(commands("sudo "), ["git", "gizmo"]);
}

#[test]
fn other_slots_of_a_wrapper_offer_no_commands() {
    // An option value, an option, an argument before the command, and a
    // command argument with candidates of its own.
    for buffer in ["sudo -u ", "sudo --us", "aws-vault exec ", "yarn run "] {
        assert!(commands(buffer).is_empty(), "{buffer:?}");
    }
    assert!(texts("sudo --us").contains(&"--user".to_string()));
}

#[test]
fn endless_wrapping_stops() {
    complete(&"sudo ".repeat(200));
}

#[tokio::test]
async fn a_js_generator_sees_the_inner_command_line() {
    let specs = tempfile::TempDir::new().unwrap();
    std::fs::write(
        specs.path().join("tool.json"),
        r#"{"name": "tool", "args": {"generators": [{
            "requires_js": true,
            "js_runtime": {
                "kind": "token_only",
                "source": "(tokens) => [{ name: tokens.join('|') }]"
            }
        }]}}"#,
    )
    .unwrap();
    std::fs::write(
        specs.path().join("wrap.json"),
        r#"{"name": "wrap", "args": {"is_command": true}}"#,
    )
    .unwrap();
    let engine = engine(specs.path());
    let buffer = "A=1 wrap -v tool x ";
    let ctx = parse_command_context(buffer, buffer.len());
    let result = engine
        .suggest_dynamic(&ctx, specs.path(), 5000)
        .await
        .unwrap();
    let names: Vec<&str> = result.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(names, ["tool|x|"]);
}
