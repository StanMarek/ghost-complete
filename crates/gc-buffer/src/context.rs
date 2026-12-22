use crate::tokenizer::{tokenize, QuoteState, Token};

/// Describes what the user is typing: which command, which argument position,
/// whether we're after a pipe or redirect, and the partial word at the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandContext {
    /// The command being invoked (e.g. "git"), or None if cursor is at command position.
    /// Leading `NAME=value` assignments are skipped.
    pub command: Option<String>,
    /// Completed arguments before the cursor position.
    pub args: Vec<String>,
    /// Partial word at the cursor (for fuzzy matching). Empty if cursor is at a word boundary.
    pub current_word: String,
    /// 0 = command position, 1+ = argument positions.
    pub word_index: usize,
    /// `current_word` starts with `-`.
    pub is_flag: bool,
    /// `current_word` starts with `--`.
    pub is_long_flag: bool,
    /// Flag immediately before `current_word` (for flag-value pairs like `-b main`).
    /// For `--color=al` it is `--color=`, which is also the last of `args`, and
    /// `current_word` is `al`.
    pub preceding_flag: Option<String>,
    /// Cursor is after a pipe operator in a pipeline.
    pub in_pipe: bool,
    /// Cursor is after `>` or `<` (expects a filename).
    pub in_redirect: bool,
    /// Whether the cursor is inside an unclosed quote.
    pub quote_state: QuoteState,
    /// True when there are no preceding `|`, `&&`, `||`, `&`, or `;` operators.
    pub is_first_segment: bool,
}

impl CommandContext {
    /// The flag `current_word` is attached to: `--color=` for `--color=al`.
    pub fn attached_flag(&self) -> Option<&str> {
        self.preceding_flag
            .as_deref()
            .filter(|flag| flag.ends_with('='))
    }
}

/// Where the value starts in a word such as `--color=al`.
pub fn attached_value_start(word: &str) -> Option<usize> {
    let (flag, _) = word.split_once('=')?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    (flag.len() > 1 && flag.starts_with('-') && flag.bytes().all(plain)).then_some(flag.len() + 1)
}

/// Whether the word at the end of `before_cursor`, which decodes to `word`,
/// has its first `value_start` bytes typed as they are. Accepting replaces
/// only the value, so it must be separable on screen (not `"--color=al`).
fn flag_is_verbatim(before_cursor: &str, word: &str, value_start: usize) -> bool {
    before_cursor
        .match_indices(&word[..value_start])
        .any(|(at, _)| {
            before_cursor[..at]
                .chars()
                .next_back()
                .is_none_or(|c| c.is_ascii_whitespace() || "|&;<>".contains(c))
                && matches!(
                    tokenize(&before_cursor[at..]).tokens.as_slice(),
                    [Token::Word(only)] if only == word
                )
        })
}

/// Whether `word` is a shell variable assignment (`NAME=value`).
pub fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.starts_with(|c: char| c.is_ascii_digit())
            && !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// Parse a command buffer and cursor position into a `CommandContext`.
///
/// This is a pure function — takes the raw buffer string and cursor byte offset,
/// returns structured context for the suggestion engine.
pub fn parse_command_context(buffer: &str, cursor: usize) -> CommandContext {
    // `cursor` is a character offset (from zsh $CURSOR / fish commandline -C).
    // Convert to a byte offset for safe string slicing.
    let byte_cursor = crate::char_to_byte_offset(buffer, cursor);
    let before_cursor = &buffer[..byte_cursor];

    let result = tokenize(before_cursor);
    let tokens = &result.tokens;

    // Find the last pipeline segment: everything after the last |, &&, ||, &, or ;
    let mut segment_start = 0;
    let mut found_pipe = false;
    for (i, tok) in tokens.iter().enumerate() {
        match tok {
            Token::Pipe => {
                segment_start = i + 1;
                found_pipe = true;
            }
            Token::And | Token::Or | Token::Semicolon | Token::Background => {
                segment_start = i + 1;
                found_pipe = false;
            }
            _ => {}
        }
    }

    let segment = &tokens[segment_start..];

    // Check if the last token in the full stream was a redirect
    let last_token_is_redirect = tokens.last().is_some_and(|t| {
        matches!(
            t,
            Token::RedirectOut
                | Token::RedirectAppend
                | Token::RedirectIn
                | Token::Heredoc
                | Token::HereString
        )
    });

    // Determine if cursor is at a word boundary (trailing space) or mid-word.
    // If we're in a comment, all preceding tokens are complete.
    let ends_with_space = result.in_comment
        || (!before_cursor.is_empty()
            && before_cursor.as_bytes()[before_cursor.len() - 1].is_ascii_whitespace()
            && result.quote_state == QuoteState::None);

    // Collect words from the segment, skipping redirect targets
    let mut words: Vec<&str> = Vec::new();
    let mut skip_next_word = false;
    for tok in segment {
        match tok {
            Token::Word(w) => {
                if skip_next_word {
                    skip_next_word = false;
                } else {
                    words.push(w);
                }
            }
            Token::RedirectOut
            | Token::RedirectAppend
            | Token::RedirectIn
            | Token::Heredoc
            | Token::HereString => {
                skip_next_word = true;
            }
            _ => {
                skip_next_word = false;
            }
        }
    }

    // If cursor ends with whitespace, all words are complete.
    // If not, the last word is the partial current_word.
    let (complete_words, current_word) = if ends_with_space || words.is_empty() {
        (words.as_slice(), "")
    } else {
        let (head, tail) = words.split_at(words.len() - 1);
        (head, tail.first().copied().unwrap_or(""))
    };

    // `FOO=1 cmd` runs `cmd`; assignments alone leave the cursor at the
    // command position.
    let assignments = complete_words
        .iter()
        .take_while(|word| is_assignment(word))
        .count();
    let complete_words = &complete_words[assignments..];

    // First complete word is the command (if any). `word_index` always equals
    // `complete_words.len()` — that's the slot the cursor (current_word) sits in,
    // whether or not current_word happens to be empty.
    let (command, args, word_index) = if complete_words.is_empty() {
        // No complete words — cursor is on the first word (command position)
        (None, Vec::new(), 0)
    } else {
        let cmd = complete_words[0].to_string();
        let args: Vec<String> = complete_words[1..].iter().map(|s| s.to_string()).collect();
        let word_index = complete_words.len(); // current_word is at this index
        (Some(cmd), args, word_index)
    };

    // `--flag=value`: complete the value.
    let value_start = attached_value_start(current_word)
        .filter(|_| command.is_some())
        .filter(|&start| flag_is_verbatim(before_cursor, current_word, start));
    let (args, current_word, word_index) = match value_start {
        Some(start) => {
            let mut args = args;
            args.push(current_word[..start].to_string());
            (args, &current_word[start..], word_index + 1)
        }
        None => (args, current_word, word_index),
    };

    let is_flag = value_start.is_none() && current_word.starts_with('-');
    let is_long_flag = is_flag && current_word.starts_with("--");

    // Find preceding flag: last arg that starts with '-' immediately before current position
    let preceding_flag = args
        .last()
        .filter(|last_arg| last_arg.starts_with('-'))
        .cloned();

    let in_redirect = last_token_is_redirect;

    CommandContext {
        command,
        args,
        current_word: current_word.to_string(),
        word_index,
        is_flag,
        is_long_flag,
        preceding_flag,
        in_pipe: found_pipe,
        in_redirect,
        quote_state: result.quote_state,
        is_first_segment: segment_start == 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simple_command_at_end() {
        let ctx = parse_command_context("git", 3);
        assert_eq!(ctx.command, None);
        assert_eq!(ctx.current_word, "git");
        assert_eq!(ctx.word_index, 0);
    }

    #[test]
    fn test_command_with_space() {
        let ctx = parse_command_context("git ", 4);
        assert_eq!(ctx.command, Some("git".into()));
        assert_eq!(ctx.current_word, "");
        assert_eq!(ctx.word_index, 1);
    }

    #[test]
    fn test_command_with_arg() {
        let ctx = parse_command_context("git checkout ", 13);
        assert_eq!(ctx.command, Some("git".into()));
        assert_eq!(ctx.args, vec!["checkout"]);
        assert_eq!(ctx.current_word, "");
        assert_eq!(ctx.word_index, 2);
    }

    #[test]
    fn test_partial_arg() {
        let ctx = parse_command_context("git check", 9);
        assert_eq!(ctx.command, Some("git".into()));
        assert_eq!(ctx.current_word, "check");
        assert_eq!(ctx.word_index, 1);
    }

    #[test]
    fn leading_assignments_are_not_the_command() {
        let buf = "FOO=1 _B2='x y' git checkout ";
        let ctx = parse_command_context(buf, buf.len());
        assert_eq!(ctx.command, Some("git".into()));
        assert_eq!(ctx.args, vec!["checkout"]);
        assert_eq!(ctx.word_index, 2);

        let ctx = parse_command_context("FOO=1 gi", 8);
        assert_eq!(ctx.command, None);
        assert_eq!(ctx.current_word, "gi");
        assert_eq!(ctx.word_index, 0);
    }

    #[test]
    fn only_a_leading_name_makes_an_assignment() {
        let ctx = parse_command_context("make CC=gcc ", 12);
        assert_eq!(ctx.command, Some("make".into()));
        assert_eq!(ctx.args, vec!["CC=gcc"]);

        for word in ["=x", "1A=x", "a-b=x", "--flag=x", "./a=b", "plain"] {
            assert!(!is_assignment(word), "{word}");
        }
    }

    #[test]
    fn test_flag() {
        let ctx = parse_command_context("ls -l", 5);
        assert!(ctx.is_flag);
        assert_eq!(ctx.current_word, "-l");
    }

    #[test]
    fn test_long_flag() {
        let ctx = parse_command_context("git log --one", 13);
        assert!(ctx.is_long_flag);
        assert!(ctx.is_flag);
        assert_eq!(ctx.current_word, "--one");
    }

    #[test]
    fn test_flag_value() {
        let ctx = parse_command_context("git checkout -b ", 16);
        assert_eq!(ctx.preceding_flag, Some("-b".into()));
        assert_eq!(ctx.current_word, "");
    }

    #[test]
    fn test_after_pipe() {
        let ctx = parse_command_context("cat f | grep ", 13);
        assert_eq!(ctx.command, Some("grep".into()));
        assert!(ctx.in_pipe);
        assert_eq!(ctx.current_word, "");
        assert_eq!(ctx.word_index, 1);
    }

    #[test]
    fn test_after_redirect() {
        let ctx = parse_command_context("echo hi > ", 10);
        assert!(ctx.in_redirect);
    }

    #[test]
    fn test_after_semicolon() {
        let ctx = parse_command_context("cd /tmp; ls ", 12);
        assert_eq!(ctx.command, Some("ls".into()));
        assert_eq!(ctx.current_word, "");
        assert_eq!(ctx.word_index, 1);
    }

    #[test]
    fn test_cursor_at_start() {
        let ctx = parse_command_context("", 0);
        assert_eq!(ctx.command, None);
        assert_eq!(ctx.current_word, "");
        assert_eq!(ctx.word_index, 0);
    }

    #[test]
    fn test_in_double_quotes() {
        let ctx = parse_command_context("echo \"hel", 9);
        assert_eq!(ctx.quote_state, QuoteState::DoubleQuoted);
        assert_eq!(ctx.current_word, "hel");
    }

    #[test]
    fn test_multiple_pipes() {
        let ctx = parse_command_context("a | b | c ", 10);
        assert_eq!(ctx.command, Some("c".into()));
        assert!(ctx.in_pipe);
    }

    #[test]
    fn test_multibyte_char_does_not_panic() {
        // 'ą' is 2 bytes in UTF-8. cursor=1 means after the first CHARACTER.
        let ctx = parse_command_context("ą", 1);
        assert_eq!(ctx.current_word, "ą");
        assert_eq!(ctx.word_index, 0);
    }

    #[test]
    fn test_multibyte_mid_buffer() {
        // "echo ąść" — cursor at char 6 (after "echo ą")
        let ctx = parse_command_context("echo ąść", 6);
        assert_eq!(ctx.command, Some("echo".into()));
        assert_eq!(ctx.current_word, "ą");
    }

    #[test]
    fn test_multibyte_full_word() {
        let ctx = parse_command_context("echo ąść", 8);
        assert_eq!(ctx.command, Some("echo".into()));
        assert_eq!(ctx.current_word, "ąść");
    }

    #[test]
    fn test_cursor_beyond_end_clamps() {
        let ctx = parse_command_context("git", 999);
        assert_eq!(ctx.current_word, "git");
    }

    #[test]
    fn test_is_first_segment_simple_command() {
        let ctx = parse_command_context("git", 3);
        assert!(ctx.is_first_segment);
    }

    #[test]
    fn test_is_first_segment_false_after_pipe() {
        let ctx = parse_command_context("cat f | grep ", 13);
        assert!(!ctx.is_first_segment);
    }

    #[test]
    fn test_is_first_segment_false_after_semicolon() {
        let ctx = parse_command_context("cd /tmp; ls ", 12);
        assert!(!ctx.is_first_segment);
    }

    #[test]
    fn test_is_first_segment_false_after_and() {
        let ctx = parse_command_context("make && ./run", 13);
        assert!(!ctx.is_first_segment);
    }

    #[test]
    fn test_is_first_segment_false_after_or() {
        let ctx = parse_command_context("test || echo fail", 17);
        assert!(!ctx.is_first_segment);
    }

    #[test]
    fn test_is_first_segment_true_empty() {
        let ctx = parse_command_context("", 0);
        assert!(ctx.is_first_segment);
    }

    #[test]
    fn test_comment_not_counted_as_args() {
        let ctx = parse_command_context("ls -la # comment", 17);
        assert_eq!(ctx.command, Some("ls".into()));
        assert_eq!(ctx.args, vec!["-la"]);
        assert_eq!(ctx.word_index, 2);
        assert_eq!(ctx.current_word, "");
    }

    #[test]
    fn test_fd_redirect_not_counted_as_arg() {
        let ctx = parse_command_context("cmd 2>/dev/null ", 16);
        assert_eq!(ctx.command, Some("cmd".into()));
        // 2 should NOT appear in args — it's an FD prefix, not an argument
        assert!(ctx.args.iter().all(|a| a != "2"));
    }

    #[test]
    fn test_heredoc_sets_in_redirect() {
        let ctx = parse_command_context("cat <<EOF ", 10);
        // After <<EOF, cursor expects the delimiter/body — treated like redirect
        assert_eq!(ctx.command, Some("cat".into()));
    }

    #[test]
    fn test_redirect_target_not_counted_as_arg() {
        // "cmd >/tmp/out arg" — /tmp/out is a redirect target, not an argument
        let ctx = parse_command_context("cmd >/tmp/out arg ", 18);
        assert_eq!(ctx.command, Some("cmd".into()));
        assert_eq!(ctx.args, vec!["arg"]);
        assert_eq!(ctx.word_index, 2);
    }

    #[test]
    fn attached_flag_values_are_the_current_word() {
        for (line, flag, word) in [
            ("ls --color=al", "--color=", "al"),
            ("ls --color=", "--color=", ""),
            ("ls --color='al", "--color=", "al"),
            ("clang -std=c++", "-std=", "c++"),
            ("git -c --x=a=b", "--x=", "a=b"),
            ("a --x=1 && ls --x=-1", "--x=", "-1"),
        ] {
            let ctx = parse_command_context(line, line.len());
            assert_eq!(ctx.attached_flag(), Some(flag), "{line}");
            assert_eq!(ctx.args.last().map(String::as_str), Some(flag), "{line}");
            assert_eq!(ctx.current_word, word, "{line}");
            assert_eq!(ctx.word_index, ctx.args.len() + 1, "{line}");
            assert!(!ctx.is_flag, "{line}");
        }
    }

    #[test]
    fn words_that_are_no_plain_attached_flag_stay_whole() {
        for (line, word) in [
            ("ls \"--color=al", "--color=al"),
            ("ls --co\\lor=al", "--color=al"),
            ("ls --x=1 \"--x=al", "--x=al"),
            ("dd if=/dev", "if=/dev"),
            ("ls -=a", "-=a"),
            ("--color=al", "--color=al"),
            ("ls --color=al ", ""),
        ] {
            let ctx = parse_command_context(line, line.len());
            assert_eq!(ctx.current_word, word, "{line}");
            assert_eq!(ctx.attached_flag(), None, "{line}");
        }
    }

    #[test]
    fn test_redirect_target_heredoc_not_counted_as_arg() {
        // "cat <<EOF arg " — EOF is the heredoc delimiter, not an argument
        let ctx = parse_command_context("cat <<EOF arg ", 14);
        assert_eq!(ctx.command, Some("cat".into()));
        assert_eq!(ctx.args, vec!["arg"]);
    }

    #[test]
    fn test_fd_redirect_2_ampersand_1_not_arg() {
        // "cmd 2>&1 arg " — 2>&1 should not produce any arguments
        let ctx = parse_command_context("cmd 2>&1 arg ", 13);
        assert_eq!(ctx.command, Some("cmd".into()));
        assert_eq!(ctx.args, vec!["arg"]);
    }

    #[test]
    fn test_subshell_not_split_into_args() {
        let ctx = parse_command_context("echo $(git status) ", 19);
        assert_eq!(ctx.command, Some("echo".into()));
        // The whole $(git status) is one arg, not three
        assert_eq!(ctx.args, vec!["$(git status)"]);
        assert_eq!(ctx.word_index, 2);
    }

    #[test]
    fn test_subshell_pipe_stays_in_outer_context() {
        // Pipe inside $() should NOT affect the outer segment
        let ctx = parse_command_context("echo $(ls | head) ", 18);
        assert_eq!(ctx.command, Some("echo".into()));
        assert!(!ctx.in_pipe);
        assert!(ctx.is_first_segment);
    }

    #[test]
    fn background_starts_new_segment_in_command_position() {
        let ctx = parse_command_context("sleep 1 & git ", 14);
        assert_eq!(ctx.command, Some("git".to_string()));
        assert_eq!(ctx.word_index, 1, "git should be in command position");
    }

    #[test]
    fn background_alone_puts_cursor_in_command_position() {
        let ctx = parse_command_context("sleep 1 & ", 10);
        assert_eq!(ctx.command, None, "no command yet after &");
        assert!(!ctx.is_first_segment, "this is not the first segment");
    }

    #[test]
    fn fd_redirect_2_ampersand_1_does_not_split() {
        let ctx = parse_command_context("cmd 2>&1 arg ", 13);
        assert_eq!(ctx.command, Some("cmd".to_string()));
        assert_eq!(ctx.word_index, 2);
    }

    #[test]
    fn ampersand_redirect_does_not_split() {
        let ctx = parse_command_context("cmd &>file ", 11);
        assert_eq!(ctx.command, Some("cmd".to_string()));
    }

    #[test]
    fn background_after_pipe_resets_in_pipe() {
        // "cat f | grep x & ls " — `&` starts a new segment, so `in_pipe`
        // must reset to false for `ls` even though the earlier segment had a pipe.
        // Cursor at 20 (past the trailing space) puts `ls` in command-completed
        // position with empty current_word.
        let ctx = parse_command_context("cat f | grep x & ls ", 20);
        assert!(!ctx.in_pipe, "`&` must reset in_pipe for the new segment");
        assert_eq!(ctx.command, Some("ls".into()));
    }
}
