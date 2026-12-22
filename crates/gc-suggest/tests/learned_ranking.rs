//! What the user runs changes the order of suggestions (#194).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use gc_buffer::parse_command_context;
use gc_config::RankingConfig;
use gc_suggest::command_log::CommandRecord;
use gc_suggest::commands::CommandsProvider;
use gc_suggest::history::HistoryProvider;
use gc_suggest::specs::SpecStore;
use gc_suggest::{Suggestion, SuggestionEngine, SuggestionKind, SuggestionSource};

fn engine(history: &[&str]) -> SuggestionEngine {
    let specs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../specs");
    let commands = ["cargo", "cat", "git", "go", "grep", "npm"];
    SuggestionEngine::with_providers(
        SpecStore::load_from_dir(&specs).unwrap().store,
        HistoryProvider::from_entries(history.iter().map(ToString::to_string).collect()),
        CommandsProvider::from_list(commands.map(String::from).to_vec()),
    )
}

fn run_with(engine: &SuggestionEngine, dir: &Path, line: &str, status: i32) {
    engine.learn(&CommandRecord {
        at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        dir: dir.to_str().unwrap().into(),
        line: line.into(),
        status,
        duration_ms: 1,
        session: 1,
    });
}

fn run(engine: &SuggestionEngine, dir: &Path, line: &str) {
    run_with(engine, dir, line, 0);
}

fn suggest(engine: &SuggestionEngine, dir: &Path, buffer: &str) -> Vec<String> {
    let ctx = parse_command_context(buffer, buffer.chars().count());
    let result = engine.suggest_sync(&ctx, dir, buffer).unwrap();
    result.iter().map(|s| s.text.clone()).collect()
}

fn position(texts: &[String], text: &str) -> usize {
    texts
        .iter()
        .position(|t| t == text)
        .unwrap_or_else(|| panic!("no {text} in {texts:?}"))
}

/// Two repositories.
fn repos() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::TempDir::new().unwrap();
    let repos = ["a", "b"].map(|name| tmp.path().join(name));
    for repo in &repos {
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("sub")).unwrap();
    }
    let [a, b] = repos;
    (tmp, a, b)
}

#[test]
fn a_subcommand_that_was_run_comes_first() {
    let (_tmp, a, _) = repos();
    let engine = engine(&[]);
    assert_ne!(suggest(&engine, &a, "git ")[0], "stash");
    run(&engine, &a, "git stash");
    assert_eq!(suggest(&engine, &a, "git ")[0], "stash");
    // `push` was run after `stash`, not after `git`.
    run(&engine, &a, "git stash push");
    assert_eq!(suggest(&engine, &a, "git ")[0], "stash");
    assert_eq!(suggest(&engine, &a, "git stash ")[0], "push");
}

#[test]
fn flags_count_where_they_were_used() {
    let (_tmp, a, _) = repos();
    let engine = engine(&[]);
    run(&engine, &a, "git commit --amend -m 'x y' > out");
    assert_eq!(suggest(&engine, &a, "git commit --")[0], "--amend");
    assert!(!suggest(&engine, &a, "git ")[0].starts_with('-'));
}

#[test]
fn a_repository_has_its_own_habits() {
    let (_tmp, a, b) = repos();
    let engine = engine(&[]);
    for _ in 0..2 {
        run(&engine, &a, "git stash");
    }
    run(&engine, &b.join("sub"), "git rebase");
    let names = suggest(&engine, &b, "git ");
    assert_eq!(names[..2], ["rebase", "stash"]);
    assert_eq!(suggest(&engine, &a.join("sub"), "git ")[0], "stash");
}

#[test]
fn projects_of_the_same_type_are_closer_than_others() {
    let (tmp, a, b) = repos();
    let here = tmp.path().join("here");
    std::fs::create_dir_all(here.join(".git")).unwrap();
    std::fs::write(b.join("Cargo.toml"), "").unwrap();
    std::fs::write(here.join("Cargo.toml"), "").unwrap();
    let engine = engine(&[]);
    run(&engine, &a, "git rebase");
    run(&engine, &b, "git stash");
    assert_eq!(suggest(&engine, &here, "git ")[..2], ["stash", "rebase"]);
}

#[test]
fn what_usually_follows_comes_first() {
    let (_tmp, a, _) = repos();
    let engine = engine(&[]);
    run(&engine, &a, "git add . && git commit -m x");
    for _ in 0..2 {
        run(&engine, &a, "git status");
    }
    assert_eq!(suggest(&engine, &a, "git ")[0], "status");
    run(&engine, &a, "git add -p");
    assert_eq!(suggest(&engine, &a, "git ")[0], "commit");

    let engine = self::engine(&[]);
    for _ in 0..2 {
        run(&engine, &a, "go build");
    }
    run(&engine, &a, "npm install");
    run(&engine, &a, "grep x y");
    run(&engine, &a, "npm install");
    assert_eq!(suggest(&engine, &a, "g")[0], "grep");
}

#[test]
fn aliases_and_wrappers_count_for_the_command_they_run() {
    let (_tmp, a, _) = repos();
    let engine = engine(&[]).with_aliases(HashMap::from([
        ("g".to_string(), vec!["git".to_string()]),
        (
            "gst".to_string(),
            vec!["git".to_string(), "stash".to_string()],
        ),
    ]));
    run(&engine, &a, "gst pop");
    assert_eq!(suggest(&engine, &a, "git ")[0], "stash");
    assert_eq!(suggest(&engine, &a, "g stash ")[0], "pop");
    for _ in 0..3 {
        run(&engine, &a, "GIT_PAGER= sudo git rebase");
    }
    assert_eq!(suggest(&engine, &a, "g ")[0], "rebase");
}

#[test]
fn generator_results_are_boosted_too() {
    let (_tmp, a, _) = repos();
    let engine = engine(&[]);
    run(&engine, &a, "git checkout zebra");
    let branches = ["alpha", "main", "zebra"].map(|name| Suggestion {
        text: name.into(),
        kind: SuggestionKind::GitBranch,
        source: SuggestionSource::Git,
        ..Default::default()
    });
    let rank = |pool: Vec<Suggestion>| {
        let ctx = parse_command_context("git checkout ", 13);
        engine.rank("", pool, usize::MAX, &ctx, &a)
    };
    let ranked = rank(branches.to_vec());
    assert_eq!(ranked[0].text, "zebra");
    // Ranked again with later results, the boost isn't added twice.
    let score = ranked[0].score;
    assert_eq!(rank(ranked)[0].score, score);
}

#[test]
fn a_habit_survives_the_result_limit() {
    let (_tmp, a, _) = repos();
    let engine = engine(&[]).with_suggest_config(3, true, 0, true, true, true, false);
    run(&engine, &a, "git worktree list");
    let names = suggest(&engine, &a, "git ");
    assert_eq!(names.len(), 3);
    assert_eq!(names[0], "worktree");
}

#[test]
fn failing_history_goes_down_and_unknown_commands_go_away() {
    let (_tmp, a, _) = repos();
    let engine = engine(&[
        "git psuh",
        "gti status",
        "git status --long",
        "git push all",
    ]);
    run_with(&engine, &a, "gti status", 127);
    run_with(&engine, &a, "git psuh", 1);
    // Left with Ctrl-C, which is no failure.
    run_with(&engine, &a, "git status --long", 130);
    let names = suggest(&engine, &a, "g");
    assert!(!names.contains(&"gti status".to_string()));
    assert!(position(&names, "git status --long") < position(&names, "git push all"));
    assert!(position(&names, "git push all") < position(&names, "git psuh"));
    // Until it works.
    run(&engine, &a, "git psuh");
    let names = suggest(&engine, &a, "g");
    assert!(position(&names, "git psuh") < position(&names, "git push all"));
}

#[test]
fn weights_of_zero_and_forgetting_turn_it_off() {
    let (_tmp, a, _) = repos();
    let before = suggest(&engine(&[]), &a, "git ");
    let off = engine(&[]).with_ranking(RankingConfig {
        directory: 0,
        project: 0,
        global: 0,
        sequence: 0,
    });
    run(&off, &a, "git stash");
    assert_eq!(suggest(&off, &a, "git "), before);

    let engine = engine(&[]);
    run(&engine, &a, "git stash");
    assert_ne!(suggest(&engine, &a, "git "), before);
    engine.forget_learned();
    assert_eq!(suggest(&engine, &a, "git "), before);
}

#[test]
fn continues_the_line_with_the_likeliest_command() {
    let (_tmp, a, b) = repos();
    let rest = |engine: &SuggestionEngine, line, dir: &Path| engine.continue_line(line, dir);

    // Without records the latest one wins.
    let engine = engine(&["git push", "git pull", "git  ", "git p\nrm x"]);
    assert_eq!(rest(&engine, "git p", &a).as_deref(), Some("ush"));
    assert_eq!(rest(&engine, "git push", &a), None);
    assert_eq!(rest(&engine, "Git p", &a), None);
    assert_eq!(rest(&engine, "  ", &a), None);

    run(&engine, &a, "git pull");
    assert_eq!(rest(&engine, "git p", &a).as_deref(), Some("ull"));
    // It is not in the history file yet.
    run(&engine, &b, "git pack-refs");
    assert_eq!(rest(&engine, "git p", &b).as_deref(), Some("ack-refs"));
    assert_eq!(rest(&engine, "git p", &a).as_deref(), Some("ull"));
}

#[test]
fn explains_the_order() {
    let (_tmp, a, _) = repos();
    let engine = engine(&[]);
    run(&engine, &a, "git stash");
    run(&engine, &a, "git status");
    let explained = engine.explain("git sta", &a).unwrap();
    let stash = explained
        .iter()
        .find(|e| e.suggestion.text == "stash")
        .unwrap();
    assert!(stash.matched > 0);
    // One less when a second has passed.
    assert!((59..=60).contains(&stash.learned.directory), "{stash:?}");
    assert!((29..=30).contains(&stash.learned.global), "{stash:?}");
    assert_eq!(
        stash.suggestion.score,
        stash.matched + stash.accepted + stash.learned.total()
    );
}
