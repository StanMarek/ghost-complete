//! Generators whose Fig source calls a helper from the module it came from,
//! run against the real specs/. The converter has to bring the helper along:
//! without it the JS throws and the popup stays empty.

use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

use gc_buffer::parse_command_context;
use gc_suggest::commands::CommandsProvider;
use gc_suggest::history::HistoryProvider;
use gc_suggest::{SpecStore, Suggestion, SuggestionEngine};
use tempfile::TempDir;

static ENGINE: LazyLock<SuggestionEngine> = LazyLock::new(|| {
    let specs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs");
    SuggestionEngine::with_providers(
        SpecStore::load_from_dir(&specs).unwrap().store,
        HistoryProvider::from_entries(vec![]),
        CommandsProvider::from_list(vec![]),
    )
});

/// What the generators of the spec offer for `line`.
async fn generated(cwd: &Path, line: &str) -> Vec<Suggestion> {
    let ctx = parse_command_context(line, line.chars().count());
    ENGINE.suggest_dynamic(&ctx, cwd, 10_000).await.unwrap()
}

async fn texts(cwd: &Path, line: &str) -> Vec<String> {
    let found = generated(cwd, line).await;
    found.into_iter().map(|s| s.text).collect()
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        // The same hashes in every run.
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn repo_with_commit(subject: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(dir.path().join("tracked.txt"), "one").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", subject]);
    dir
}

#[tokio::test]
async fn git_offers_commits_where_it_takes_one() {
    let repo = repo_with_commit("fix: the first commit");
    // Longer than the 7 characters Fig cuts hashes to.
    git(repo.path(), &["config", "core.abbrev", "12"]);
    let hash = git(repo.path(), &["log", "-1", "--format=%h"]);
    assert_eq!(hash.len(), 12);

    for line in [
        "git revert ",
        "git cherry-pick ",
        "git reset ",
        "git rebase --onto ",
        "git commit --fixup ",
        "git diff ",
        "git switch ",
        "git branch --contains ",
        "git bisect bad ",
        "git blame --ignore-rev ",
        "git tag --points-at ",
    ] {
        let found = generated(repo.path(), line).await;
        let commit = found.iter().find(|s| s.text == hash);
        let commit = commit.unwrap_or_else(|| panic!("{line:?} offers {found:?}"));
        assert_eq!(
            commit.description.as_deref(),
            Some("fix: the first commit"),
            "{line:?}"
        );
    }
}

/// The JS runtime drops a result above 256 KiB, which is about 2000 commits.
#[tokio::test]
async fn the_newest_commit_comes_first() {
    let repo = repo_with_commit("0");
    for i in 1..40 {
        git(
            repo.path(),
            &["commit", "-q", "--allow-empty", "-m", &i.to_string()],
        );
    }
    let log = git(repo.path(), &["log", "--format=%h"]);
    let newest_first: Vec<&str> = log.lines().collect();
    assert!(
        !newest_first.is_sorted(),
        "the hashes don't tell the orders apart"
    );

    for line in ["git revert ", "git diff "] {
        assert_eq!(popup_commits(repo.path(), line, "").await, newest_first);
    }

    // Typing the start of a hash keeps the order of those that match it.
    let digit = &newest_first[0][..1];
    let matching: Vec<&str> = newest_first
        .iter()
        .copied()
        .filter(|hash| hash.starts_with(digit))
        .collect();
    let found = popup_commits(repo.path(), "git revert ", digit).await;
    assert_eq!(found[..matching.len()], matching);
}

/// The commits offered for `word` after `line`, in the order of the popup.
async fn popup_commits(cwd: &Path, line: &str, word: &str) -> Vec<String> {
    let line = format!("{line}{word}");
    let ctx = parse_command_context(&line, line.chars().count());
    let found = ENGINE.suggest_dynamic(&ctx, cwd, 10_000).await.unwrap();
    let ranked = ENGINE.rank(word, found, usize::MAX, &ctx, cwd);
    let commits = ranked.into_iter().filter(|s| s.description.is_some());
    commits.map(|s| s.text).collect()
}

#[tokio::test]
async fn git_offers_commits_in_a_repository_with_a_long_history() {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    let mut stream = String::new();
    for n in 1..=3000 {
        let subject = format!("commit number {n} with a subject of an ordinary length");
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter t <t@example.com> {n} +0000\ndata {}\n{subject}\n",
            subject.len()
        ));
    }
    let input = dir.path().join("stream");
    std::fs::write(&input, stream).unwrap();
    let status = Command::new("git")
        .args(["fast-import", "--quiet"])
        .current_dir(dir.path())
        .stdin(std::fs::File::open(&input).unwrap())
        .status();
    assert!(status.unwrap().success());

    assert_eq!(generated(dir.path(), "git revert ").await.len(), 3000);
}

#[tokio::test]
async fn git_status_and_rm_offer_changed_files() {
    let repo = repo_with_commit("init");
    std::fs::write(repo.path().join("tracked.txt"), "two").unwrap();
    for line in ["git status ", "git rm "] {
        let found = texts(repo.path(), line).await;
        assert!(found.contains(&"tracked.txt".into()), "{line:?}: {found:?}");
    }
}

/// `git restore` rejects untracked files. The native git provider lists what
/// each of these commands takes; Fig's generator lists every changed file.
#[tokio::test]
async fn changed_files_come_from_the_native_provider_alone() {
    let repo = repo_with_commit("init");
    std::fs::write(repo.path().join("tracked.txt"), "two").unwrap();
    std::fs::write(repo.path().join("untracked.txt"), "").unwrap();
    for line in ["git add ", "git stage ", "git restore "] {
        assert!(generated(repo.path(), line).await.is_empty(), "{line:?}");
        let ctx = parse_command_context(line, line.len());
        let sync = ENGINE.suggest_sync(&ctx, repo.path(), line).unwrap();
        let kinds = format!("{:?}", sync.git_generators);
        assert!(kinds.contains("ChangedFiles"), "{line:?}: {kinds}");
    }
}

#[tokio::test]
async fn yaml_files_are_read_without_a_yaml_parser() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("copilot")).unwrap();
    std::fs::write(
        dir.path().join("copilot/.workspace"),
        "application: my-app\n",
    )
    .unwrap();
    assert_eq!(texts(dir.path(), "copilot deploy --app ").await, ["my-app"]);

    std::fs::write(
        dir.path().join(".pre-commit-config.yaml"),
        "repos:\n  - repo: https://example.com/hooks\n    rev: v1\n    hooks:\n      \
         - id: black\n      - name: Lint\n        id: \"ruff\"  # fast\n",
    )
    .unwrap();
    assert_eq!(
        texts(dir.path(), "pre-commit run ").await,
        ["black", "ruff"]
    );
}
