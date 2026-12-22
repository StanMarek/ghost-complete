//! `command_completion`: completions for commands without a spec, from the
//! program itself (cobra, clap) or from zsh's completion functions.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use gc_buffer::CommandContext;

use super::{Provider, ProviderCtx, ProviderKind, ProviderResolution};
use crate::latency;
use crate::probe::{self, Candidate};
use crate::types::{Suggestion, SuggestionKind, SuggestionSource};
use crate::zsh_capture;

const CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_CACHED: usize = 64;

/// `[suggest.providers]` fields that say what may be asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sources {
    pub cobra: bool,
    /// Commands known to answer clap's dynamic completion.
    pub clap: Vec<String>,
    pub zsh: bool,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            cobra: true,
            clap: Vec::new(),
            zsh: true,
        }
    }
}

impl Sources {
    /// `None` when there is nothing to ask about this command.
    pub(crate) fn resolution(&self, ctx: &CommandContext) -> Option<ProviderResolution> {
        // Not `./tool`: its completion could run code that the user only
        // means to look at.
        let command = ctx.command.as_deref().filter(|name| !name.contains('/'))?;
        let clap = self.clap.iter().any(|name| name == command);
        if !(self.cobra || clap || self.zsh) {
            return None;
        }
        let mut args = ctx.args.clone();
        let attached = ctx.attached_flag().unwrap_or_default();
        if !attached.is_empty() {
            args.pop();
        }
        let mut params = BTreeMap::from([
            ("command".to_string(), command.to_string()),
            ("attached".to_string(), attached.to_string()),
        ]);
        // No word has a NUL.
        if !args.is_empty() {
            params.insert("args".to_string(), args.join("\0"));
        }
        for (source, on) in [("cobra", self.cobra), ("clap", clap), ("zsh", self.zsh)] {
            if on {
                params.insert(source.to_string(), String::new());
            }
        }
        Some(ProviderResolution {
            kind: ProviderKind::CommandCompletion,
            params: Arc::new(params),
        })
    }
}

pub struct CommandCompletion;

impl Provider for CommandCompletion {
    fn name(&self) -> &'static str {
        "command_completion"
    }

    async fn generate(&self, ctx: &ProviderCtx) -> Result<Vec<Suggestion>> {
        let Some(command) = ctx.params.get("command") else {
            return Ok(Vec::new());
        };
        let attached = ctx.params.get("attached").map_or("", String::as_str);
        let partial = format!("{attached}{}", stem(&ctx.current_token));
        let key = (ctx.params.clone(), partial.clone(), ctx.cwd.clone());
        if let Some(known) = cached(&key) {
            return Ok(known);
        }

        let args: Vec<String> = match ctx.params.get("args") {
            Some(args) => args.split('\0').map(str::to_string).collect(),
            None => Vec::new(),
        };
        let found = ask(ctx, command, &args, &partial).await;
        let suggestions: Vec<Suggestion> = found
            .into_iter()
            .filter_map(|(value, description)| {
                let text = value.strip_prefix(attached).unwrap_or(&value).to_string();
                (!text.is_empty()).then(|| Suggestion {
                    kind: if text.starts_with('-') {
                        SuggestionKind::Flag
                    } else {
                        SuggestionKind::ProviderValue
                    },
                    text,
                    description,
                    source: SuggestionSource::Provider,
                    ..Default::default()
                })
            })
            .collect();
        remember(key, suggestions.clone());
        Ok(suggestions)
    }
}

/// The first source that knows the command answers for it.
async fn ask(ctx: &ProviderCtx, command: &str, args: &[String], partial: &str) -> Vec<Candidate> {
    let is_on = |source: &str| ctx.params.contains_key(source);
    let path = ctx.env.get("PATH").map_or("", String::as_str);
    let program = probe::find_program(command, path);

    if let Some(program) = &program {
        if is_on("cobra") && is_cobra(program.clone()).await {
            let run = probe::cobra(program, args, partial, &ctx.cwd, &ctx.env, probe::TIMEOUT);
            if let Some(found) = answer("cobra_probe", command, run).await {
                return found;
            }
        }
        if is_on("clap") {
            let run = probe::clap(program, command, args, partial, &ctx.cwd, &ctx.env);
            if let Some(found) = answer("clap_complete", command, run).await {
                return found;
            }
        }
    }
    if is_on("zsh") {
        let words: Vec<String> = [command.to_string()]
            .into_iter()
            .chain(args.iter().cloned())
            .collect();
        let run = zsh_capture::complete(&words, partial, &ctx.cwd, &ctx.env);
        if let Some(found) = answer("zsh_completion", command, run).await {
            return found;
        }
    }
    Vec::new()
}

/// `None` if it failed, so that the next one is asked.
async fn answer(
    source: &'static str,
    command: &str,
    run: impl std::future::Future<Output = Result<Vec<Candidate>>>,
) -> Option<Vec<Candidate>> {
    match latency::generator(source, run).await {
        Ok(found) => {
            tracing::debug!(source, command, found = found.len(), "command completed");
            Some(found)
        }
        Err(e) => {
            tracing::debug!(source, command, "can't complete the command: {e:#}");
            None
        }
    }
}

async fn is_cobra(program: PathBuf) -> bool {
    tokio::task::spawn_blocking(move || probe::is_cobra(&program))
        .await
        .unwrap_or(false)
}

/// The part of the word that decides what is offered. The rest only filters,
/// which the popup does, so all of `foo --ver` shares the answer for `foo -`.
fn stem(word: &str) -> &str {
    match word.rfind(['/', ':', ',', '=', '@']) {
        Some(at) => &word[..=at],
        None if word.starts_with('-') => "-",
        None => "",
    }
}

type Key = (Arc<BTreeMap<String, String>>, String, PathBuf);
type Cache = HashMap<Key, (Instant, Vec<Suggestion>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn cached(key: &Key) -> Option<Vec<Suggestion>> {
    let cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let (at, known) = cache.as_ref()?.get(key)?;
    (at.elapsed() < CACHE_TTL).then(|| known.clone())
}

fn remember(key: Key, suggestions: Vec<Suggestion>) {
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let cache = cache.get_or_insert_default();
    cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
    if cache.len() >= MAX_CACHED {
        cache.clear();
    }
    cache.insert(key, (Instant::now(), suggestions));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_start_of_a_word_decides() {
        for (word, expected) in [
            ("", ""),
            ("sta", ""),
            ("-", "-"),
            ("--ver", "-"),
            ("--color=al", "--color="),
            ("host:/tmp/a", "host:/tmp/"),
            ("a,b", "a,"),
        ] {
            assert_eq!(stem(word), expected, "{word}");
        }
    }

    #[test]
    fn asks_nothing_about_a_path_or_when_all_is_off() {
        let ctx = |line: &str| gc_buffer::parse_command_context(line, line.len());
        let on = Sources::default();
        assert!(on.resolution(&ctx("foo ")).is_some());
        assert!(on.resolution(&ctx("./foo ")).is_none());
        let off = Sources {
            cobra: false,
            clap: vec!["bar".into()],
            zsh: false,
        };
        assert!(off.resolution(&ctx("foo ")).is_none());
        let params = off.resolution(&ctx("bar a --b=c")).unwrap().params;
        let expected = [
            ("args", "a"),
            ("attached", "--b="),
            ("clap", ""),
            ("command", "bar"),
        ];
        assert!(params.iter().map(|(k, v)| (&**k, &**v)).eq(expected));
    }
}
