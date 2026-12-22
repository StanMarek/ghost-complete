use gc_suggest::SuggestionKind;
use unicode_width::UnicodeWidthStr;

use crate::render::sanitize_display_text;

const KINDS: [SuggestionKind; 12] = [
    SuggestionKind::Command,
    SuggestionKind::Subcommand,
    SuggestionKind::Flag,
    SuggestionKind::FilePath,
    SuggestionKind::Directory,
    SuggestionKind::GitBranch,
    SuggestionKind::GitTag,
    SuggestionKind::GitRemote,
    SuggestionKind::History,
    SuggestionKind::EnvVar,
    SuggestionKind::ProviderValue,
    SuggestionKind::EnumValue,
];

/// A new kind also goes into [`KINDS`].
fn nerd_icon(kind: SuggestionKind) -> &'static str {
    match kind {
        SuggestionKind::Command => "\u{F120}",    // nf-fa-terminal
        SuggestionKind::Subcommand => "\u{F0DA}", // nf-fa-chevron_right
        SuggestionKind::Flag => "\u{F024}",       // nf-fa-flag
        SuggestionKind::FilePath => "\u{F15B}",   // nf-fa-file
        SuggestionKind::Directory => "\u{F07B}",  // nf-fa-folder
        SuggestionKind::GitBranch => "\u{E0A0}",  // nf-pl-branch
        SuggestionKind::GitTag => "\u{F02B}",     // nf-fa-tag
        SuggestionKind::GitRemote => "\u{F0C1}",  // nf-fa-link
        SuggestionKind::History => "\u{F1DA}",    // nf-fa-history
        SuggestionKind::EnvVar => "$",
        SuggestionKind::ProviderValue => "\u{F0AD}", // nf-fa-wrench — dynamic arg value from a native provider
        SuggestionKind::EnumValue => "\u{F0CB}",     // nf-fa-list_ol — enumerated arg value
    }
}

fn ascii_icon(kind: SuggestionKind) -> &'static str {
    match kind {
        SuggestionKind::Command => ">",
        SuggestionKind::Subcommand => "+",
        SuggestionKind::Flag => "-",
        SuggestionKind::FilePath => ".",
        SuggestionKind::Directory => "/",
        SuggestionKind::GitBranch => "*",
        SuggestionKind::GitTag => "#",
        SuggestionKind::GitRemote => "@",
        SuggestionKind::History => "!",
        SuggestionKind::EnvVar => "$",
        SuggestionKind::ProviderValue => "=",
        SuggestionKind::EnumValue => ":",
    }
}

/// Shown instead of the icon of a destructive suggestion, whatever the icon
/// set. ASCII, so it survives any font.
pub(crate) const DANGER_ICON: char = '!';

/// The gutter in front of every suggestion: its icon and the spaces around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconSet {
    gutters: Vec<(SuggestionKind, String)>,
    cols: usize,
}

impl Default for IconSet {
    fn default() -> Self {
        Self::nerd(&[])
    }
}

impl IconSet {
    /// Nerd Font glyphs, except for the kinds in `overrides`.
    pub fn nerd(overrides: &[(SuggestionKind, &str)]) -> Self {
        Self::build(nerd_icon, overrides)
    }

    /// ASCII characters, except for the kinds in `overrides`.
    pub fn ascii(overrides: &[(SuggestionKind, &str)]) -> Self {
        Self::build(ascii_icon, overrides)
    }

    /// No icons, only the space that separates text from the popup's edge.
    pub fn none() -> Self {
        Self {
            gutters: Vec::new(),
            cols: 1,
        }
    }

    fn build(
        base: fn(SuggestionKind) -> &'static str,
        overrides: &[(SuggestionKind, &str)],
    ) -> Self {
        let icons = KINDS.map(|kind| {
            let icon = overrides
                .iter()
                .find(|(k, _)| *k == kind)
                .map_or(base(kind), |(_, icon)| icon);
            (kind, sanitize_display_text(icon))
        });
        // Icons of different widths are padded to the widest, so the text
        // after them lines up.
        let width = |icon: &str| UnicodeWidthStr::width(icon);
        let widest = icons.iter().map(|(_, i)| width(i)).max().unwrap_or(0);

        // Nerd Font glyphs are private-use codepoints, which unicode-width
        // counts as 1 column but some terminals draw as 2. Reserve the wider
        // form, or a row could run past the popup's edge.
        let cols = icons
            .iter()
            .map(|(_, icon)| 2 + widest + icon.chars().filter(|c| is_private_use(*c)).count())
            .max()
            .unwrap_or(2);
        let gutters = icons
            .into_iter()
            .map(|(kind, icon)| {
                let pad = " ".repeat(widest - width(&icon));
                (kind, format!(" {icon}{pad} "))
            })
            .collect();
        Self { gutters, cols }
    }

    /// The text to write in front of a suggestion of this kind.
    pub(crate) fn gutter(&self, kind: SuggestionKind) -> &str {
        self.gutters
            .iter()
            .find(|(k, _)| *k == kind)
            .map_or(" ", |(_, gutter)| gutter)
    }

    /// What goes before and after [`DANGER_ICON`] to make a gutter as wide as
    /// the others. Without icons the marker takes the only column.
    pub(crate) fn danger_padding(&self) -> (&'static str, String) {
        let width = UnicodeWidthStr::width(self.gutter(SuggestionKind::Flag));
        let before = if width >= 3 { " " } else { "" };
        (before, " ".repeat(width - before.len() - 1))
    }

    /// Display columns to reserve for the gutter; see [`Self::build`] for why
    /// it can be more than the gutter's text measures.
    pub fn cols(&self) -> usize {
        self.cols
    }
}

fn is_private_use(c: char) -> bool {
    matches!(c, '\u{E000}'..='\u{F8FF}' | '\u{F0000}'..='\u{FFFFD}' | '\u{100000}'..='\u{10FFFD}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nerd_gutter_reserves_the_second_glyph_column() {
        let icons = IconSet::nerd(&[]);
        assert_eq!(icons.cols(), 4);
        assert_eq!(icons.gutter(SuggestionKind::GitBranch), " \u{E0A0} ");
        assert_eq!(icons.gutter(SuggestionKind::EnvVar), " $ ");
    }

    #[test]
    fn ascii_gutter_is_exactly_as_wide_as_its_text() {
        let icons = IconSet::ascii(&[]);
        assert_eq!(icons.cols(), 3);
        for kind in KINDS {
            let gutter = icons.gutter(kind);
            assert!(gutter.is_ascii());
            assert_eq!(gutter.len(), 3);
        }
    }

    #[test]
    fn no_icons_leaves_one_space() {
        let icons = IconSet::none();
        assert_eq!(icons.cols(), 1);
        assert_eq!(icons.gutter(SuggestionKind::Flag), " ");
    }

    #[test]
    fn the_danger_gutter_is_as_wide_as_the_others() {
        let all_empty = KINDS.map(|kind| (kind, ""));
        for icons in [
            IconSet::nerd(&[]),
            IconSet::ascii(&[]),
            IconSet::ascii(&[(SuggestionKind::Flag, "\u{1F6A9}")]),
            IconSet::ascii(&all_empty),
            IconSet::none(),
        ] {
            let (before, after) = icons.danger_padding();
            let width = UnicodeWidthStr::width(icons.gutter(SuggestionKind::Flag));
            assert_eq!(before.len() + 1 + after.len(), width);
        }
    }

    #[test]
    fn overrides_keep_the_text_aligned() {
        let icons = IconSet::ascii(&[
            (SuggestionKind::GitBranch, "\u{1F33F}"),
            (SuggestionKind::Flag, ""),
        ]);
        assert_eq!(icons.cols(), 4);
        for kind in KINDS {
            assert_eq!(UnicodeWidthStr::width(icons.gutter(kind)), 4, "{kind:?}");
        }
        assert_eq!(icons.gutter(SuggestionKind::GitBranch), " \u{1F33F} ");
        assert_eq!(icons.gutter(SuggestionKind::Flag), "    ");
    }

    #[test]
    fn a_glyph_override_in_ascii_mode_gets_its_second_column() {
        let icons = IconSet::ascii(&[(SuggestionKind::GitBranch, "\u{E0A0}")]);
        assert_eq!(icons.cols(), 4);
        assert_eq!(icons.gutter(SuggestionKind::Flag), " - ");
    }

    #[test]
    fn override_control_characters_never_reach_the_terminal() {
        let icons = IconSet::nerd(&[(SuggestionKind::Flag, "\x1bc")]);
        assert_eq!(icons.gutter(SuggestionKind::Flag), " c ");
    }
}
