//! `zoxide_dirs`: frequently used directories from zoxide, for `cd`.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;

use super::util::{is_binary_missing, spawn_with_timeout};
use super::{Provider, ProviderCtx};
use crate::priority::Priority;
use crate::types::{Suggestion, SuggestionKind, SuggestionSource};

const TIMEOUT: Duration = Duration::from_millis(1_000);
/// Rows offered before anything is typed, and once something is.
const MAX_UNTYPED: usize = 5;
const MAX_TYPED: usize = 10;

pub struct ZoxideDirs;

impl Provider for ZoxideDirs {
    fn name(&self) -> &'static str {
        "zoxide_dirs"
    }

    async fn generate(&self, ctx: &ProviderCtx) -> Result<Vec<Suggestion>> {
        self.generate_with_binary(ctx, "zoxide").await
    }
}

impl ZoxideDirs {
    async fn generate_with_binary(
        &self,
        ctx: &ProviderCtx,
        binary: &str,
    ) -> Result<Vec<Suggestion>> {
        // A word with a slash is a path being typed out.
        if ctx.current_token.contains('/') || ctx.current_token.starts_with('~') {
            return Ok(Vec::new());
        }
        match spawn_with_timeout(
            &ctx.cwd,
            binary,
            ["query", "--list", "--score"],
            Some(&ctx.env),
            TIMEOUT,
        )
        .await
        {
            Ok(stdout) => Ok(parse(&stdout, &ctx.current_token, &ctx.cwd)),
            Err(error) if is_binary_missing(&error) => Ok(Vec::new()),
            Err(error) => {
                // Also what an empty database looks like.
                tracing::debug!(error = %error, "zoxide query failed");
                Ok(Vec::new())
            }
        }
    }
}

/// Lines are `<score> <path>`, best first. Like zoxide itself, match the
/// typed fragment against the last component of the path.
fn parse(stdout: &str, token: &str, cwd: &Path) -> Vec<Suggestion> {
    let token = token.to_lowercase();
    let max = if token.is_empty() {
        MAX_UNTYPED
    } else {
        MAX_TYPED
    };
    stdout
        .lines()
        .filter_map(|line| Some(line.trim_start().split_once(' ')?.1))
        .filter(|dir| {
            let path = Path::new(dir);
            // The directory itself, and its children, which are listed.
            path.is_absolute()
                && path != cwd
                && path.parent() != Some(cwd)
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().to_lowercase().contains(&token))
        })
        .take(max)
        .enumerate()
        .map(|(rank, dir)| Suggestion {
            text: format!("{dir}/"),
            description: Some("zoxide".to_string()),
            kind: SuggestionKind::Directory,
            source: SuggestionSource::Zoxide,
            // Below the local directories (25) and above history (10), in
            // zoxide's order.
            priority: Some(Priority::new(24 - rank as u8)),
            ..Default::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const LIST: &str = "  80.0 /home/me/work/Projects\n  12.5 /home/me/my projects\n   4.0 /here\n   2.0 /here/projects\n   1.0 /projects/other\n   0.5 /a\n   0.5 /b\n   0.5 /c\n";

    fn texts(token: &str) -> Vec<String> {
        parse(LIST, token, Path::new("/here"))
            .into_iter()
            .map(|s| s.text)
            .collect()
    }

    #[test]
    fn the_last_component_is_matched() {
        assert_eq!(
            texts("proj"),
            ["/home/me/work/Projects/", "/home/me/my projects/"]
        );
    }

    #[test]
    fn a_few_are_offered_before_anything_is_typed() {
        let all = texts("");
        assert_eq!(all.len(), MAX_UNTYPED);
        assert!(!all.iter().any(|dir| dir.starts_with("/here")));
    }

    #[test]
    fn they_rank_below_local_directories() {
        for s in parse(LIST, "", Path::new("/here")) {
            let priority = s.priority.unwrap();
            assert!(priority < SuggestionKind::Directory.base_priority());
            assert!(priority > SuggestionKind::History.base_priority());
        }
    }

    #[tokio::test]
    async fn nothing_without_zoxide_or_for_a_typed_path() {
        let ctx =
            |token: &str| ProviderCtx::new("/".into(), Arc::default(), token.to_string()).unwrap();
        let missing = ZoxideDirs
            .generate_with_binary(&ctx("proj"), "/nonexistent/zoxide")
            .await
            .unwrap();
        assert!(missing.is_empty());
        let path = ZoxideDirs
            .generate_with_binary(&ctx("src/pro"), "/bin/echo")
            .await
            .unwrap();
        assert!(path.is_empty());
    }
}
