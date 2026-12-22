//! What zsh itself would complete, from its completion functions.
//!
//! `/usr/share/zsh` and Homebrew packages come with functions for many
//! commands that we have no spec for. They only run inside zsh's line editor,
//! so a second zsh on a pty of its own completes the line and prints the
//! matches. It reads none of the user's startup files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::probe::{self, Candidate, SHELL_FPATH};

/// Usually 60 ms, but 300 ms and more when the dump has to be written.
const TIMEOUT: Duration = Duration::from_secs(3);
const DUMP_PREFIX: &str = "zcompdump-";
const MAX_DUMP_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Starts the zsh that completes, and prints what it reports.
const OUTER: &str = include_str!("zsh_capture/outer.zsh");
const INNER: &str = include_str!("zsh_capture/inner.zsh");

/// The values that can follow `words` (the command first) for the word that
/// starts with `partial`.
pub async fn complete(
    words: &[String],
    partial: &str,
    env: &HashMap<String, String>,
) -> Result<Vec<Candidate>> {
    let Some(line) = command_line(words, partial) else {
        return Ok(Vec::new());
    };
    let zsh = zsh(env).context("no zsh")?;
    let fpath = env.get(SHELL_FPATH).map(String::as_str).unwrap_or("");
    let dump = dump_file(&zsh, fpath).context("no state directory")?;

    let mut command = Command::new(&zsh);
    command
        .env_clear()
        .envs(env)
        .env_remove("HISTFILE")
        .env_remove("FPATH")
        .env("TERM", "xterm")
        .env("_GC_ZSH", &zsh)
        .env("_GC_INNER", INNER)
        .env("_GC_DUMP", &dump)
        .env("_GC_CAPTURE_FPATH", fpath)
        .env("_GC_COMMAND", &words[0])
        .env("_GC_LINE", line)
        .args(["-f", "-c", OUTER])
        // Not where the user is: see `_make` in inner.zsh.
        .current_dir("/");
    Ok(parse(&probe::run(command, TIMEOUT).await?))
}

/// `None` for words that we rather not hand to code that may expand them.
/// Unlike with Tab, the user didn't ask for that.
fn command_line(words: &[String], partial: &str) -> Option<String> {
    let is_plain = |word: &str| {
        word.chars()
            .all(|c| c.is_alphanumeric() || "_-./:=@%+,".contains(c))
    };
    let mut line = String::new();
    for word in words {
        if word.contains(['`', '$']) || word.contains(char::is_control) {
            return None;
        }
        if is_plain(word) && !word.is_empty() && !word.starts_with('=') {
            line.push_str(word);
        } else {
            line.push_str(&format!("'{}'", word.replace('\'', r"'\''")));
        }
        line.push(' ');
    }
    (is_plain(partial) && !partial.starts_with('=')).then(|| line + partial)
}

/// The user's shell, whose functions `$fpath` has, or any zsh.
fn zsh(env: &HashMap<String, String>) -> Option<PathBuf> {
    env.get("SHELL")
        .map(PathBuf::from)
        .filter(|shell| shell.is_absolute() && shell.file_name().is_some_and(|name| name == "zsh"))
        .or_else(|| probe::find_program("zsh", env.get("PATH")?))
        .filter(|shell| shell.exists())
}

/// `compinit` writes this index of all completion functions. Its name changes
/// when a directory in `fpath` does.
fn dump_file(zsh: &Path, fpath: &str) -> Option<PathBuf> {
    let dir = gc_config::state_dir()?;
    let mut hash = Sha256::new();
    hash.update(zsh.as_os_str().as_encoded_bytes());
    for path in [zsh].into_iter().chain(fpath.split(':').map(Path::new)) {
        let modified = path.metadata().and_then(|meta| meta.modified()).ok();
        hash.update(format!("{}\0{modified:?}\0", path.display()));
    }
    let hash = hash.finalize();
    let name: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
    let file = dir.join(format!("{DUMP_PREFIX}{name}"));
    if !file.exists() {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::debug!("can't create {}: {e}", dir.display());
            return None;
        }
        remove_old_dumps(&dir);
    }
    Some(file)
}

fn remove_old_dumps(dir: &Path) {
    let is_old = |file: &std::fs::DirEntry| {
        file.file_name().to_string_lossy().starts_with(DUMP_PREFIX)
            && file
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|at| {
                    SystemTime::now()
                        .duration_since(at)
                        .is_ok_and(|age| age > MAX_DUMP_AGE)
                })
    };
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    for file in files.filter(is_old) {
        let _ = std::fs::remove_file(file.path());
    }
}

/// Entries are between \x01 and \x03, with \x02 between the match and how zsh would
/// list it, which is the match again, spaces and the description.
fn parse(output: &str) -> Vec<Candidate> {
    let mut seen = std::collections::HashSet::new();
    output
        .split('\x03')
        .filter_map(|entry| {
            // Whatever the function printed comes before it.
            let (_, entry) = entry.rsplit_once('\x01')?;
            let (value, listed) = entry.split_once('\x02')?;
            let value = value.trim_end();
            let listed = listed.trim_start();
            let description = listed
                .strip_prefix(value)
                .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
                .unwrap_or(listed);
            probe::candidate((value, description))
        })
        .filter(|(value, _)| seen.insert(value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn hands_zsh_only_words_that_cannot_run_anything() {
        let line = |w: &[&str], partial| command_line(&words(w), partial);
        assert_eq!(
            line(&["foo", "a b", "it's", "", "=ls", "x;y"], "--c=").unwrap(),
            r"foo 'a b' 'it'\''s' '' '=ls' 'x;y' --c="
        );
        assert_eq!(line(&["foo", "$(rm x)"], ""), None);
        assert_eq!(line(&["foo", "`rm x`"], ""), None);
        assert_eq!(line(&["foo", "a\nrm x\n"], ""), None);
        assert_eq!(line(&["foo"], "a;b"), None);
        assert_eq!(line(&["foo"], "\x03"), None);
        assert_eq!(line(&["foo"], "=ls"), None);
    }

    #[test]
    fn reads_matches_and_their_descriptions() {
        let output =
            "noise\x01-v\x02-v    be verbose\x03\x01--all\x02\x03\x01-v\x02again\x03\
                      \x01plain\x02plain\x03noise\x011\x02one of them\x03\x01--out=\x02--out  file\x03\
                      \x01bad\x1b\x02x\x03noise";
        let some = |text: &str| Some(text.to_string());
        assert_eq!(
            parse(output),
            [
                ("-v".to_string(), some("be verbose")),
                ("--all".to_string(), None),
                ("plain".to_string(), None),
                ("1".to_string(), some("one of them")),
                ("--out=".to_string(), some("--out  file")),
            ]
        );
    }
}
