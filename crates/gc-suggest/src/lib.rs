//! Suggestion engine with multiple providers and fuzzy ranking.
//!
//! Dispatches to providers (filesystem, git, history, `$PATH` commands,
//! Fig-compatible JSON specs) and fuzzy-ranks results with `nucleo`.

pub mod alias;
pub(crate) mod alias_expand;
pub mod aws;
pub mod cache;
pub mod command_log;
pub mod commands;
pub mod context;
pub mod embedded;
mod engine;
mod env;
mod file_label;
mod filesystem;
pub mod frecency;
pub mod fuzzy;
pub mod git;
mod git_status;
pub mod history;
mod js_arity;
pub mod js_runtime;
pub mod json_path;
pub mod latency;
mod learned;
pub mod mirror;
pub mod path_filter;
pub mod pipeline;
pub mod preview;
pub mod priority;
pub mod probe;
mod provider;
pub mod providers;
pub mod script;
pub mod shell_runner;
pub mod spec_dirs;
pub mod specs;
pub mod ssh;
mod tool_alias;
pub mod transform;
pub mod types;
mod wrapper;
mod zsh_capture;

pub use embedded::{
    embedded_filenames, embedded_spec_contents, embedded_spec_count,
    purge_embedded_cache_if_present,
};
pub use engine::{Explained, SuggestionEngine, SyncResult};
pub use json_path::{JsonPath, JsonPathSegment};
pub use learned::Bonus;
pub use pipeline::try_run_pipeline;
pub use specs::{
    check_json_depth, embedded_corpus_counters, parse_spec_checked_and_sanitized,
    sanitize_spec_strings, spawn_spec_cache_sweep, spawn_spec_cache_sweep_for_test, AliasConflict,
    AliasConflictDisposition, AliasConflictKind, AliasOwner, CompletionSpec, EvictionReport,
    SpecCacheSweep, SpecEntry, SpecEntryLoadError, SpecLoadResult, SpecLocation, SpecLookupError,
    SpecResolutionCounters, SpecStore, SweepReport, MAX_SPEC_JSON_DEPTH,
};
pub use types::{FileStatus, Suggestion, SuggestionKind, SuggestionSource, CURSOR_PLACEHOLDER};
