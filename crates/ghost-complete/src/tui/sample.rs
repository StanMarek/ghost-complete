use gc_suggest::{Suggestion, SuggestionKind, SuggestionSource};

pub fn sample_suggestions() -> Vec<Suggestion> {
    vec![
        Suggestion {
            text: "checkout".to_string(),
            description: Some("Switch branches or restore files".to_string()),
            kind: SuggestionKind::Subcommand,
            source: SuggestionSource::Spec,
            score: 100,
            match_indices: vec![0, 1, 2], // "che" highlighted
            ..Default::default()
        },
        Suggestion {
            text: "commit".to_string(),
            description: Some("Record changes to the repository".to_string()),
            kind: SuggestionKind::Subcommand,
            source: SuggestionSource::Spec,
            score: 95,
            match_indices: vec![0, 1],
            ..Default::default()
        },
        Suggestion {
            text: "--force".to_string(),
            description: Some("Force the operation".to_string()),
            kind: SuggestionKind::Flag,
            source: SuggestionSource::Spec,
            score: 80,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "src/main.rs".to_string(),
            description: None,
            kind: SuggestionKind::FilePath,
            source: SuggestionSource::Filesystem,
            score: 70,
            match_indices: vec![4, 5, 6, 7],
            ..Default::default()
        },
        Suggestion {
            text: "target/".to_string(),
            description: None,
            kind: SuggestionKind::Directory,
            source: SuggestionSource::Filesystem,
            score: 60,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "feature/config-tui".to_string(),
            description: None,
            kind: SuggestionKind::GitBranch,
            source: SuggestionSource::Git,
            score: 50,
            match_indices: vec![8, 9, 10, 11, 12, 13],
            ..Default::default()
        },
        Suggestion {
            text: "cargo build --release".to_string(),
            description: Some("from history".to_string()),
            kind: SuggestionKind::History,
            source: SuggestionSource::History,
            score: 40,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "push".to_string(),
            description: Some("Update remote refs".to_string()),
            kind: SuggestionKind::Subcommand,
            source: SuggestionSource::Spec,
            score: 90,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "merge".to_string(),
            description: Some("Join two or more development histories".to_string()),
            kind: SuggestionKind::Subcommand,
            source: SuggestionSource::Spec,
            score: 85,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "rebase".to_string(),
            description: Some("Reapply commits on top of another base tip".to_string()),
            kind: SuggestionKind::Subcommand,
            source: SuggestionSource::Spec,
            score: 82,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "stash".to_string(),
            description: Some("Stash the changes in a dirty working directory".to_string()),
            kind: SuggestionKind::Subcommand,
            source: SuggestionSource::Spec,
            score: 78,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "--verbose".to_string(),
            description: Some("Show more detailed output".to_string()),
            kind: SuggestionKind::Flag,
            source: SuggestionSource::Spec,
            score: 75,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "Cargo.toml".to_string(),
            description: None,
            kind: SuggestionKind::FilePath,
            source: SuggestionSource::Filesystem,
            score: 65,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "README.md".to_string(),
            description: None,
            kind: SuggestionKind::FilePath,
            source: SuggestionSource::Filesystem,
            score: 62,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "$HOME".to_string(),
            description: Some("Home directory path".to_string()),
            kind: SuggestionKind::EnvVar,
            source: SuggestionSource::Spec,
            score: 55,
            match_indices: vec![],
            ..Default::default()
        },
        Suggestion {
            text: "v0.7.0".to_string(),
            description: None,
            kind: SuggestionKind::GitTag,
            source: SuggestionSource::Git,
            score: 45,
            match_indices: vec![],
            ..Default::default()
        },
    ]
}
