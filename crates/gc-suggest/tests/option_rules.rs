//! What is listed given the options already on the line, and what accepting
//! inserts, against the real specs/.

use std::path::Path;
use std::sync::LazyLock;

use gc_buffer::parse_command_context;
use gc_suggest::commands::CommandsProvider;
use gc_suggest::history::HistoryProvider;
use gc_suggest::specs::{parse_spec_checked_and_sanitized, resolve_spec, validate_spec_generators};
use gc_suggest::{SpecStore, Suggestion, SuggestionEngine};

static ENGINE: LazyLock<SuggestionEngine> = LazyLock::new(|| {
    let specs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs");
    SuggestionEngine::with_providers(
        SpecStore::load_from_dir(&specs).unwrap().store,
        HistoryProvider::from_entries(vec!["ls --color=always".into()]),
        CommandsProvider::from_list(vec!["git".into()]),
    )
});

fn complete(buffer: &str) -> Vec<Suggestion> {
    let cwd = tempfile::TempDir::new().unwrap();
    std::fs::write(cwd.path().join("always.txt"), "").unwrap();
    let ctx = parse_command_context(buffer, buffer.len());
    ENGINE
        .suggest_sync(&ctx, cwd.path(), buffer)
        .unwrap()
        .suggestions
}

fn offers(buffer: &str, text: &str) -> bool {
    complete(buffer).iter().any(|s| s.text == text)
}

fn find(buffer: &str, text: &str) -> Suggestion {
    complete(buffer)
        .into_iter()
        .find(|s| s.text == text)
        .unwrap_or_else(|| panic!("`{buffer}` doesn't offer {text}"))
}

#[test]
fn a_used_option_is_not_offered_again() {
    assert!(offers("git commit --am", "--amend"));
    assert!(!offers("git commit --amend --am", "--amend"));
    // Any of its names counts, attached or combined.
    assert!(offers("git commit --mess", "--message"));
    for used in ["-m x", "--message x", "--message=x", "-qm x", "-mfix"] {
        assert!(
            !offers(&format!("git commit {used} --mess"), "--message"),
            "{used}"
        );
    }
    // A flag of the parent command says nothing about the subcommand's.
    assert!(offers("git --version commit --verb", "--verbose"));
}

#[test]
fn repeatable_options_stay() {
    assert!(offers("curl -H a -H b --head", "--header"));
    assert!(offers("docker run -e A=1 --en", "--env"));
    // `ssh -v` may be given three times.
    assert!(offers("ssh -v -v -", "-v"));
    assert!(offers("ssh -vv -", "-v"));
    assert!(!offers("ssh -v -v -v -", "-v"));
    assert!(!offers("ssh -vvv -", "-v"));
}

#[test]
fn conflicting_options_are_hidden() {
    assert!(offers("git reset --no-q", "--no-quiet"));
    assert!(!offers("git reset -q --no-q", "--no-quiet"));
    assert!(!offers("git reset --no-quiet --q", "--quiet"));
}

#[test]
fn an_option_with_an_unmet_dependency_ranks_below_the_others() {
    let last = |buffer: &str| complete(buffer).last().unwrap().text.clone();
    assert_eq!(last("git reset --pathspec-f"), "--pathspec-file-nul");
    let waiting = find("git reset --pathspec-f", "--pathspec-file-nul");
    let ready = find(
        "git reset --pathspec-from-file=x --pathspec-f",
        "--pathspec-file-nul",
    );
    assert!(waiting.priority < ready.priority || ready.priority.is_none());
}

#[test]
fn a_required_separator_is_inserted_with_the_name() {
    let insert = |buffer, text| find(buffer, text).insert_value;
    assert_eq!(
        insert("git log --auth", "--author").as_deref(),
        Some("--author=")
    );
    assert_eq!(insert("git commit --amen", "--amend"), None);
}

#[test]
fn the_value_after_the_separator_completes() {
    let texts: Vec<_> = complete("ls --color=")
        .into_iter()
        .map(|s| s.text)
        .collect();
    assert!(texts.contains(&"always".to_string()), "{texts:?}");
    // Its values only: no flags, files or history.
    assert!(!texts
        .iter()
        .any(|t| t.starts_with('-') || t.contains(".txt") || t.contains(' ')));
    assert!(offers("ls --color=al", "always"));
    // Unknown flags, and commands without a spec, offer nothing...
    assert!(complete("ls --nonsense=al").is_empty());
    assert!(complete("no-such-command --file=al").is_empty());
    // ...unless the value is a path.
    assert!(offers("no-such-command --file=./al", "./always.txt"));
}

#[test]
fn insert_values_name_the_picked_option() {
    let spec = parse_spec_checked_and_sanitized(
        r#"{"name": "t", "options": [
            {"name": ["-m", "--message"], "insert_value": "-m '{cursor}'", "args": {"name": "x"}},
            {"name": ["-U", "--unified"], "requires_separator": "=", "args": {"name": "n"}},
            {"name": ["--when"], "requires_separator": "=", "args": {"name": "n", "isOptional": true}}
        ]}"#,
    )
    .unwrap();
    let inserts: Vec<_> = resolve_spec(&spec, &parse_command_context("t ", 2))
        .options
        .into_iter()
        .map(|s| (s.text, s.insert_value))
        .collect();
    let some = |s: &str| Some(s.to_string());
    assert_eq!(
        inserts,
        [
            ("-m".into(), some("-m '{cursor}'")),
            ("--message".into(), some("--message '{cursor}'")),
            ("-U".into(), None),
            ("--unified".into(), some("--unified=")),
            ("--when".into(), None),
        ]
    );
}

#[test]
fn dangerous_options_are_marked_and_do_not_run_on_accept() {
    for (buffer, text) in [
        ("rm -", "-r"),
        ("git push --forc", "--force"),
        ("git reset --har", "--hard"),
        ("sudo git reset --har", "--hard"),
    ] {
        let s = find(buffer, text);
        assert!(s.is_dangerous && !s.may_run_on_accept(), "{buffer}");
    }
    assert!(find("git commit --amen", "--amend").may_run_on_accept());
}

#[test]
fn hidden_entries_resolve_but_are_not_listed() {
    assert!(!offers("cargo build --al", "--all"));
    assert!(!offers("cargo read-man", "read-manifest"));
    assert!(offers("cargo read-manifest --manifest", "--manifest-path"));
}

#[test]
fn fields_that_cannot_work_are_reported() {
    let mut spec = parse_spec_checked_and_sanitized(
        r#"{"name": "t",
            "subcommands": [
                {"name": "run", "insert_value": "run\n"},
                {"name": "esc", "insert_value": "a\u001b[Ab"}
            ],
            "options": [
                {"name": ["--a"], "is_repeatable": 0},
                {"name": ["--b"], "requires_separator": "="},
                {"name": ["--c"], "insert_value": "{cursor}{cursor}"},
                {"name": ["--d"], "insertValue": "\n"}
            ]}"#,
    )
    .unwrap();
    let warnings = validate_spec_generators(&mut spec);
    assert_eq!(warnings.len(), 5, "{warnings:#?}");
    // A trailing newline would run the line.
    assert_eq!(spec.subcommands[0].insert_value.as_deref(), Some("run"));
}

#[test]
fn an_attached_value_does_not_swallow_the_subcommand() {
    assert!(offers("git --git-dir=x commit --amen", "--amend"));
}
