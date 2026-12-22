use crate::priority::Priority;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum SuggestionKind {
    Command,
    Subcommand,
    Flag,
    FilePath,
    Directory,
    GitBranch,
    GitTag,
    GitRemote,
    History,
    EnvVar,
    /// Dynamic, spec-driven argument value produced by a native provider
    /// (e.g. arduino-cli FQBNs, pandoc format names, conda env names,
    /// multipass VM names, macOS `defaults` domains). Grouped with other
    /// arg-position values for sort order, and given its own frecency
    /// bucket so accepting one provider's value does not boost unrelated
    /// values with the same text from a different provider.
    ProviderValue,
    /// Static enum-style value declared in `args.suggestions` inside a spec.
    /// Sits between `Subcommand`/`ProviderValue` (70) and `EnvVar` (50) so enum
    /// values surface above environment variables, generic $PATH commands, and
    /// flags but below subcommands and dynamic provider results.
    EnumValue,
}

impl SuggestionKind {
    /// Short tag used as a component in frecency keys so that different kinds
    /// under the same command don't share a score bucket.
    pub fn key_tag(self) -> &'static str {
        match self {
            Self::Command => "cmd",
            Self::Subcommand => "sub",
            Self::Flag => "flag",
            Self::FilePath => "file",
            Self::Directory => "dir",
            Self::GitBranch => "branch",
            Self::GitTag => "tag",
            Self::GitRemote => "remote",
            Self::History => "hist",
            Self::EnvVar => "env",
            Self::ProviderValue => "provider",
            Self::EnumValue => "enum",
        }
    }

    /// Base priority for this `SuggestionKind` when the suggestion does
    /// not declare its own. Numbers chosen so that branches > generator
    /// output > flags > filesystem, with comfortable headroom for spec
    /// overrides.
    pub fn base_priority(self) -> Priority {
        Priority::new(match self {
            Self::GitBranch => 80,
            Self::GitTag => 75,
            Self::GitRemote => 70,
            Self::Subcommand => 70,
            Self::ProviderValue => 70,
            Self::EnvVar => 50,
            Self::Command => 40,
            Self::EnumValue => 65,
            Self::Flag => 30,
            Self::Directory => 25,
            Self::FilePath => 20,
            Self::History => 10,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum SuggestionSource {
    Filesystem,
    Git,
    History,
    Commands,
    Spec,
    Script,
    Env,
    SshConfig,
    /// Native providers (e.g. `arduino_cli_boards`). Distinct from
    /// `Spec`/`Script` so providers are identifiable in telemetry and
    /// downstream filtering without overlapping the legacy paths.
    Provider,
    /// Directories zoxide knows about, offered to `cd`. They rank below
    /// everything but history, whatever the query.
    Zoxide,
}

/// Git status of a file row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum FileStatus {
    /// Changed in the working tree, whether or not it is staged as well.
    Modified,
    Deleted,
    /// Staged, with no further change.
    Staged,
    Untracked,
    Conflicted,
}

impl FileStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Deleted => "deleted",
            Self::Staged => "staged",
            Self::Untracked => "untracked",
            Self::Conflicted => "conflicted",
        }
    }
}

/// Marks the cursor's place in [`Suggestion::insert_value`].
pub const CURSOR_PLACEHOLDER: &str = "{cursor}";

#[derive(Debug, Clone, serde::Serialize)]
pub struct Suggestion {
    pub text: String,
    /// Other names the query may match (`rb` for npm's `rebuild`). They are
    /// never shown or inserted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub description: Option<String>,
    pub kind: SuggestionKind,
    pub source: SuggestionSource,
    pub score: u32,
    pub match_indices: Vec<u32>,
    /// Spec-declared rank hint, range 0..=100. When `None`, falls back to
    /// the kind's base priority (see `SuggestionKind::base_priority`).
    /// Higher values rank earlier in the popup.
    pub priority: Option<Priority>,
    /// Place in the output of its generator, where that order means something
    /// (`keep_order`). Decides between equals, which otherwise go by `text`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// Set through [`Suggestion::set_file_status`], which keeps the
    /// description in step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_status: Option<FileStatus>,
    /// Text to insert instead of `text`. `{cursor}` marks where the cursor
    /// goes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insert_value: Option<String>,
    /// Destructive: marked in the popup and never run by `accept_and_enter`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_dangerous: bool,
}

impl Suggestion {
    /// Set or clear the git status, which leads the description:
    /// `modified · Rust`.
    pub fn set_file_status(&mut self, status: Option<FileStatus>) {
        const SEPARATOR: &str = " · ";
        if self.file_status == status {
            return;
        }
        let mut description = self.description.take();
        if let Some(old) = self.file_status {
            description = description
                .as_deref()
                .and_then(|text| text.strip_prefix(old.label())?.strip_prefix(SEPARATOR))
                .map(str::to_string);
        }
        self.description = match (status, description) {
            (Some(status), Some(text)) => Some(format!("{}{SEPARATOR}{text}", status.label())),
            (Some(status), None) => Some(status.label().to_string()),
            (None, text) => text,
        };
        self.file_status = status;
    }

    /// Whether accepting it may also run the line. Not when it is
    /// destructive, nor when it inserts something the popup didn't show,
    /// which often still lacks a value.
    pub fn may_run_on_accept(&self) -> bool {
        !self.is_dangerous && self.insert_value.is_none()
    }
}

impl Default for Suggestion {
    fn default() -> Self {
        // Neutral default: `ProviderValue` + `Provider` is a kind/source
        // pair with no legacy overlap, so the default does not pretend to
        // be a shell command or a Commands-source entry. Every production
        // call site that builds a `Suggestion` via `..Default::default()`
        // sets `kind` and `source` explicitly; this default is only
        // observable when a caller forgets to, and picking a neutral
        // "dynamic arg-value" bucket is strictly better than defaulting
        // to Command (which would misclassify silently).
        Self {
            text: String::new(),
            aliases: Vec::new(),
            description: None,
            kind: SuggestionKind::ProviderValue,
            source: SuggestionSource::Provider,
            score: 0,
            match_indices: Vec::new(),
            priority: None,
            position: None,
            file_status: None,
            insert_value: None,
            is_dangerous: false,
        }
    }
}

#[cfg(test)]
mod kind_invariants {
    use super::*;

    // Pin the behavioral contracts for `ProviderValue` + the neutral
    // `Suggestion::default()`. Silent drift in any of these values would
    // cross-pollute frecency buckets (key_tag) or mis-rank the popup
    // (base priority) without being caught by the relative-ordering tests
    // in `engine.rs`.
    #[test]
    fn provider_value_contract() {
        assert_eq!(SuggestionKind::ProviderValue.key_tag(), "provider");
        assert_eq!(SuggestionKind::ProviderValue.base_priority().get(), 70);
        assert_eq!(Suggestion::default().kind, SuggestionKind::ProviderValue);
        assert_eq!(Suggestion::default().source, SuggestionSource::Provider);
    }

    #[test]
    fn suggestion_priority_defaults_to_none() {
        let s = Suggestion::default();
        assert_eq!(s.priority, None);
    }

    #[test]
    fn enum_value_contract() {
        assert_eq!(SuggestionKind::EnumValue.key_tag(), "enum");
        assert_eq!(SuggestionKind::EnumValue.base_priority().get(), 65);
    }
}
