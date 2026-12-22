//! Aliases from git's and cargo's own config, against the real specs/.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use gc_buffer::parse_command_context;
use gc_suggest::commands::CommandsProvider;
use gc_suggest::git::GitQueryKind;
use gc_suggest::history::HistoryProvider;
use gc_suggest::{SpecStore, SuggestionEngine, SyncResult};
use tempfile::TempDir;

static ENGINE: LazyLock<SuggestionEngine> = LazyLock::new(|| {
    let specs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs");
    SuggestionEngine::with_providers(
        SpecStore::load_from_dir(&specs).unwrap().store,
        HistoryProvider::from_entries(vec![]),
        CommandsProvider::from_list(vec![]),
    )
    .with_aliases(HashMap::from([("g".into(), vec!["git".into()])]))
    .with_tool_aliases()
});

fn complete(cwd: &Path, buffer: &str) -> SyncResult {
    let ctx = parse_command_context(buffer, buffer.len());
    ENGINE.suggest_sync(&ctx, cwd, buffer).unwrap()
}

fn texts(cwd: &Path, buffer: &str) -> Vec<String> {
    let result = complete(cwd, buffer);
    result.suggestions.into_iter().map(|s| s.text).collect()
}

/// Aliases load in the background: ask until `alias` is listed.
fn wait_for(cwd: &Path, buffer: &str, alias: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !texts(cwd, buffer).iter().any(|t| t == alias) {
        assert!(Instant::now() < deadline, "{alias} never listed");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn git_repo(aliases: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status();
    assert!(status.unwrap().success());
    let config = dir.path().join(".git/config");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(config, format!("{text}[alias]\n{aliases}")).unwrap();
    dir
}

#[test]
fn a_git_alias_completes_like_the_subcommand() {
    let repo = git_repo(
        "gcxco = checkout\n gcxcm = commit -m\n gcxchain = gcxco\n gcxloop = gcxloop\n\
         gcxsh = !touch pwned\n checkout = log\n",
    );
    let cwd = repo.path();
    wait_for(cwd, "git gcx", "gcxco");

    let branches = |line| {
        let kinds = complete(cwd, line).git_generators;
        kinds.contains(&GitQueryKind::Branches)
    };
    for line in [
        "git gcxco ",
        "git GCXCO ",
        "git gcxchain ",
        "g gcxco ",
        "sudo git gcxco ",
        "git --git-dir=.git gcxco ",
        "git -C . gcxco ",
    ] {
        assert!(branches(line), "{line}");
    }
    assert!(texts(cwd, "git gcxco --trac").contains(&"--track".to_string()));
    // The alias already used `-m`, whose value this is.
    assert!(!texts(cwd, "git gcxcm ").contains(&"--amend".to_string()));

    // Neither a cycle nor a shell alias resolves to anything.
    complete(cwd, "git gcxloop ");
    complete(cwd, "git gcxsh ");
    assert!(!cwd.join("pwned").exists());

    // Git ignores an alias that hides a command.
    assert!(!texts(cwd, "git checkout --onel").contains(&"--oneline".to_string()));
}

#[test]
fn git_aliases_are_listed_among_the_subcommands() {
    let repo = git_repo("gcxco = checkout\n gcxsh = !touch pwned\n");
    let cwd = repo.path();
    wait_for(cwd, "git gcx", "gcxco");
    let description = |alias: &str| {
        let found = complete(cwd, "git gcx").suggestions.into_iter();
        found
            .filter(|s| s.text == alias)
            .map(|s| s.description.unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(description("gcxco"), ["alias → checkout"]);
    assert_eq!(description("gcxsh"), ["alias → !touch pwned"]);
    // Only where a subcommand goes.
    assert!(!texts(cwd, "git log gcx").contains(&"gcxco".to_string()));
    assert!(!texts(cwd, "git -C gcx").contains(&"gcxco".to_string()));
}

#[test]
fn a_cargo_alias_from_a_parent_directory_resolves() {
    let dir = TempDir::new().unwrap();
    let cwd = dir.path().join("src");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir(dir.path().join(".cargo")).unwrap();
    std::fs::write(
        dir.path().join(".cargo/config.toml"),
        "[alias]\ngcxr = 'run --release'\n",
    )
    .unwrap();
    wait_for(&cwd, "cargo gcx", "gcxr");
    let flags = texts(&cwd, "cargo gcxr --");
    assert!(flags.contains(&"--example".to_string()), "{flags:?}");
    assert!(!flags.contains(&"--release".to_string()));
}

/// A repository's config may be hostile. Loading, listing, resolving and
/// running generators for its aliases must not execute anything it names.
#[tokio::test]
async fn nothing_a_repository_config_defines_is_executed() {
    let repo = git_repo(
        "gcxsh = !touch pwned\n gcxsub = \"checkout;touch pwned\"\n\
         gcxexp = checkout $(touch pwned)\n gcxopt = -c core.pager='touch pwned' -p log\n\
         gcxadd = add `touch pwned`\n\
         [pager]\n config = touch pwned\n[core]\n pager = touch pwned\n",
    );
    let cwd = repo.path();
    wait_for(cwd, "git gcx", "gcxsh");
    for alias in ["gcxsh", "gcxsub", "gcxexp", "gcxopt", "gcxadd"] {
        for rest in ["", "x", "--", "--staged "] {
            let line = format!("git {alias} {rest}");
            let ctx = parse_command_context(&line, line.len());
            let result = complete(cwd, &line);
            let _ = ENGINE
                .run_generators(&result.script_generators, &ctx, cwd, 5_000)
                .await;
            let _ = ENGINE.resolve_git(&result.git_generators, cwd, "").await;
        }
    }
    assert!(!cwd.join("pwned").exists());
}
