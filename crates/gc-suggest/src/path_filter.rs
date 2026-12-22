//! Which files a `template: "filepaths"` generator offers.
//!
//! The declarative form of the options Fig's `filepaths({ extensions, … })`
//! helper takes, with the same rules: a file is offered when any criterion
//! accepts it, and folders stay on offer so the user can descend into them.

use regex::Regex;
use serde::Deserialize;

use crate::types::{Suggestion, SuggestionKind};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathFilter {
    /// Extensions without the leading dot. `tar.gz` matches `a.tar.gz`, and
    /// `gz` matches it too.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// Exact file names.
    #[serde(default)]
    pub equals: Vec<String>,
    /// Regex searched for in the file name. Checked by
    /// [`crate::specs::validate_spec_generators`] at load time.
    #[serde(default, deserialize_with = "deserialize_pattern")]
    pub matches: Option<NamePattern>,
    /// Whether folders are offered.
    #[serde(default = "default_folders")]
    pub folders: bool,
}

fn default_folders() -> bool {
    true
}

/// A pattern and, unless it is invalid, its compiled form.
#[derive(Debug, Clone)]
pub struct NamePattern {
    pub source: String,
    regex: Option<Regex>,
}

impl NamePattern {
    pub fn is_valid(&self) -> bool {
        self.regex.is_some()
    }
}

/// Never fails on a bad pattern: that would take the whole spec down with it.
fn deserialize_pattern<'de, D>(deserializer: D) -> Result<Option<NamePattern>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let source = Option::<String>::deserialize(deserializer)?;
    Ok(source.map(|source| NamePattern {
        regex: Regex::new(&source).ok(),
        source,
    }))
}

impl PathFilter {
    /// Whether to offer `suggestion`, a filesystem suggestion whose text is
    /// the path as typed.
    pub fn accepts(&self, suggestion: &Suggestion) -> bool {
        if suggestion.kind == SuggestionKind::Directory {
            return self.folders;
        }
        let name = suggestion
            .text
            .rsplit_once('/')
            .map_or(suggestion.text.as_str(), |(_, name)| name);
        self.accepts_file(name)
    }

    fn accepts_file(&self, name: &str) -> bool {
        if self.extensions.is_empty() && self.equals.is_empty() && self.matches.is_none() {
            return true;
        }
        self.equals.iter().any(|equal| equal == name)
            || self
                .extensions
                .iter()
                .any(|extension| has_extension(name, extension))
            || self
                .matches
                .as_ref()
                .and_then(|pattern| pattern.regex.as_ref())
                .is_some_and(|regex| regex.is_match(name))
    }
}

fn has_extension(name: &str, extension: &str) -> bool {
    name.strip_suffix(extension)
        .is_some_and(|stem| stem.ends_with('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(json: &str) -> PathFilter {
        serde_json::from_str(json).unwrap()
    }

    fn entry(text: &str, kind: SuggestionKind) -> Suggestion {
        Suggestion {
            text: text.into(),
            kind,
            ..Default::default()
        }
    }

    #[test]
    fn extensions_match_the_end_of_the_name() {
        let f = filter(r#"{"extensions": ["js", "tar.gz"]}"#);
        assert!(f.accepts_file("index.js"));
        assert!(f.accepts_file("vite.config.js"));
        assert!(f.accepts_file("a.tar.gz"));
        assert!(!f.accepts_file("a.gz"));
        assert!(!f.accepts_file("js"));
        assert!(!f.accepts_file("notjs"));
        assert!(!f.accepts_file("index.json"));
    }

    #[test]
    fn any_criterion_is_enough() {
        let f = filter(r#"{"equals": ["Makefile"], "extensions": ["mk"], "matches": "^\\.env"}"#);
        assert!(f.accepts_file("Makefile"));
        assert!(f.accepts_file("rules.mk"));
        assert!(f.accepts_file(".env.local"));
        assert!(!f.accepts_file("Makefile.bak"));
    }

    #[test]
    fn matches_the_name_not_the_directory() {
        let f = filter(r#"{"equals": ["Cargo.toml"], "matches": "^src"}"#);
        assert!(f.accepts(&entry("sub/Cargo.toml", SuggestionKind::FilePath)));
        assert!(!f.accepts(&entry("src/main.rs", SuggestionKind::FilePath)));
    }

    #[test]
    fn folders_are_kept_unless_excluded() {
        let dir = entry("src/", SuggestionKind::Directory);
        assert!(filter(r#"{"extensions": ["js"]}"#).accepts(&dir));
        let no_folders = filter(r#"{"folders": false}"#);
        assert!(!no_folders.accepts(&dir));
        assert!(no_folders.accepts(&entry("a.txt", SuggestionKind::FilePath)));
    }

    #[test]
    fn an_invalid_pattern_deserializes_and_is_reported() {
        let f = filter(r#"{"matches": "("}"#);
        assert!(!f.matches.as_ref().unwrap().is_valid());
        assert!(!f.accepts_file("a"));
    }
}
