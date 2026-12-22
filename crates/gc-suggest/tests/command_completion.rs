//! Commands without a spec are completed by a real zsh (#196).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use gc_buffer::parse_command_context;
use gc_suggest::providers::command_completion::Sources;
use gc_suggest::providers::ProviderCtx;
use gc_suggest::types::{Suggestion, SuggestionKind};
use gc_suggest::SuggestionEngine;

const FUNCTION: &str = r#"#compdef foo
print noise
_arguments '-v[be verbose]' '--out=[where to write]:file:_files' \
  '--color=[when]:when:(always never)' '1:command:((sta\:"Start it" stop\:"Stop it"))' '*:file:_files'
"#;

async fn complete(engine: &SuggestionEngine, home: &Path, line: &str) -> Vec<Suggestion> {
    let ctx = parse_command_context(line, line.len());
    let sync = engine.suggest_sync(&ctx, home, line).unwrap();
    let env = HashMap::from([
        ("HOME".into(), home.display().to_string()),
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("SHELL".into(), "/bin/zsh".into()),
        ("_GC_FPATH".into(), fpath(home)),
    ]);
    let ctx = ProviderCtx {
        cwd: home.into(),
        env: Arc::new(env),
        current_token: ctx.current_word,
        params: Arc::new(BTreeMap::new()),
    };
    let query = ctx.current_token.clone();
    let mut all = Vec::new();
    for (_, found) in engine
        .resolve_provider_kinds(&sync.provider_generators, &ctx, &query)
        .await
    {
        all.extend(found.unwrap());
    }
    all.sort_by(|a, b| a.text.cmp(&b.text));
    all
}

fn fpath(home: &Path) -> String {
    let out = std::process::Command::new("/bin/zsh")
        .args(["-f", "-c", "print -rn -- ${(j.:.)fpath}"])
        .output()
        .unwrap();
    let fpath = String::from_utf8(out.stdout).unwrap();
    format!("{}:{fpath}", home.join("functions").display())
}

fn texts(found: &[Suggestion]) -> Vec<(&str, Option<&str>)> {
    found
        .iter()
        .map(|s| (s.text.as_str(), s.description.as_deref()))
        .collect()
}

// One test, because it sets a variable of the process.
#[tokio::test]
async fn zsh_completes_what_has_no_spec() {
    if !Path::new("/bin/zsh").exists() {
        assert!(std::env::var_os("CI").is_none(), "zsh not found on CI");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    std::env::set_var("XDG_STATE_HOME", home.join("state"));
    std::fs::create_dir(home.join("functions")).unwrap();
    std::fs::write(home.join("functions/_foo"), FUNCTION).unwrap();
    std::fs::write(home.join(".zshrc"), "touch ~/sourced").unwrap();

    std::fs::write(home.join("Makefile"), "X != touch ran\nall:\n").unwrap();

    let specs = home.join("specs");
    std::fs::create_dir(&specs).unwrap();
    std::fs::write(specs.join("bar.json"), r#"{"name":"bar"}"#).unwrap();
    let engine = SuggestionEngine::new(&[specs]).unwrap();

    let found = complete(&engine, &home, "foo ").await;
    assert_eq!(
        texts(&found),
        [("sta", Some("Start it")), ("stop", Some("Stop it"))]
    );
    let found = complete(&engine, &home, "foo --").await;
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().all(|s| s.kind == SuggestionKind::Flag));
    assert_eq!(found[1].description.as_deref(), Some("where to write"));
    let found = complete(&engine, &home, "foo --color=al").await;
    assert_eq!(texts(&found), [("always", None)]);

    // Would show the makefile's directory if it ran there.
    std::fs::write(
        home.join("functions/_cwd"),
        "#compdef cwd\n[[ -e Makefile ]] && compadd here\n",
    )
    .unwrap();
    let evil = format!("gmake -f {} ", home.join("Makefile").display());
    // `gmake` would evaluate the makefile, nobody knows `unknown`, `bar` has a
    // spec, and the others could run something.
    for line in [
        "gmake ",
        evil.as_str(),
        "eval gmake ",
        "eval foo ",
        "cwd ",
        "unknown ",
        "bar ",
        "foo $(touch ran) ",
        "foo `touch ran` ",
    ] {
        assert!(complete(&engine, &home, line).await.is_empty(), "{line}");
    }
    let off = engine.with_fallback(Sources {
        cobra: false,
        clap: Vec::new(),
        zsh: false,
    });
    assert!(complete(&off, &home, "foo st").await.is_empty());
    for file in ["sourced", "ran"] {
        assert!(!home.join(file).exists(), "{file}");
    }
}
