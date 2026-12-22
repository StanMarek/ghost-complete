//! Previews for the description box: the start of a file, the entries of a
//! directory, the last commit of a branch.
//!
//! What a preview shows is untrusted: every line is stripped of control
//! characters here, before it gets near the terminal. Loading one must also
//! have no effects, since it happens just by moving the selection. So nothing
//! is read that isn't a regular file, nothing is downloaded, and git runs
//! with fetching turned off.

use std::fs::Metadata;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::filesystem::absolute;
use crate::git_status::git;
use crate::types::{Suggestion, SuggestionKind};

/// Bytes read of a file.
const MAX_FILE_BYTES: u64 = 16 * 1024;
/// Directory entries looked at.
const MAX_ENTRIES: usize = 10_000;
/// More than any terminal is wide.
const MAX_LINE_CHARS: usize = 400;
const TAB_WIDTH: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(2);

/// Which kinds of suggestions get a preview.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreviewKinds {
    pub files: bool,
    pub directories: bool,
    pub branches: bool,
}

/// Something that can be previewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewTarget {
    File(PathBuf),
    Directory(PathBuf),
    Branch { repo: PathBuf, name: String },
}

impl PreviewTarget {
    pub fn of(suggestion: &Suggestion, cwd: &Path, kinds: PreviewKinds) -> Option<Self> {
        let text = &suggestion.text;
        match suggestion.kind {
            SuggestionKind::FilePath if kinds.files => Some(Self::File(absolute(text, cwd))),
            SuggestionKind::Directory if kinds.directories => {
                Some(Self::Directory(absolute(text, cwd)))
            }
            SuggestionKind::GitBranch if kinds.branches => Some(Self::Branch {
                repo: cwd.to_path_buf(),
                name: text.clone(),
            }),
            _ => None,
        }
    }

    /// At most `max_lines` lines, safe to print. Empty if there is nothing to
    /// show.
    pub async fn load(self, max_lines: usize) -> Vec<String> {
        let load = async {
            match self {
                Self::File(path) => blocking(move || file_lines(&path, max_lines)).await,
                Self::Directory(path) => blocking(move || directory_lines(&path, max_lines)).await,
                Self::Branch { repo, name } => branch_lines(&repo, &name).await,
            }
        };
        let mut lines = tokio::time::timeout(TIMEOUT, load)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        lines.truncate(max_lines);
        lines.iter().map(|line| printable(line)).collect()
    }
}

async fn blocking(f: impl FnOnce() -> Option<Vec<String>> + Send + 'static) -> Option<Vec<String>> {
    tokio::task::spawn_blocking(f).await.ok()?
}

/// `line` without anything a terminal acts on, and without the characters
/// that reorder or hide text.
fn printable(line: &str) -> String {
    let mut out = String::new();
    let mut cols = 0;
    for c in line.chars().take(MAX_LINE_CHARS) {
        if c == '\t' {
            let spaces = TAB_WIDTH - cols % TAB_WIDTH;
            out.extend(std::iter::repeat_n(' ', spaces));
            cols += spaces;
        } else if !c.is_control() && !is_invisible_format(c) {
            out.push(c);
            cols += 1;
        }
    }
    out.truncate(out.trim_end().len());
    out
}

fn is_invisible_format(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

fn file_lines(path: &Path, max_lines: usize) -> Option<Vec<String>> {
    // Before opening: opening a device can have effects of its own.
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    if is_not_downloaded(&meta) {
        return Some(vec![format!("not downloaded, {}", human_size(meta.len()))]);
    }
    let file = open_nonblocking(path).ok()?;
    // Again, in case it was replaced in between.
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES).read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() {
        return Some(vec!["empty".to_string()]);
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => Some(text),
        // Cut off within a character.
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok(),
        Err(_) => None,
    };
    match text {
        Some(text) if !text.contains('\0') => {
            Some(text.lines().take(max_lines).map(str::to_string).collect())
        }
        _ => Some(vec![format!("binary, {}", human_size(meta.len()))]),
    }
}

/// Opening a FIFO without a writer would block otherwise.
fn open_nonblocking(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    options.open(path)
}

/// Whether macOS would fetch the content from iCloud (or another file
/// provider) when it is read.
#[cfg(target_os = "macos")]
fn is_not_downloaded(meta: &Metadata) -> bool {
    const SF_DATALESS: u32 = 0x4000_0000;
    std::os::macos::fs::MetadataExt::st_flags(meta) & SF_DATALESS != 0
}

#[cfg(not(target_os = "macos"))]
fn is_not_downloaded(_: &Metadata) -> bool {
    false
}

fn directory_lines(path: &Path, max_lines: usize) -> Option<Vec<String>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    if is_not_downloaded(&meta) {
        return Some(vec!["not downloaded".to_string()]);
    }
    let mut names: Vec<String> = std::fs::read_dir(path)
        .ok()?
        .take(MAX_ENTRIES)
        .flatten()
        .map(|entry| {
            let mut name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                name.push('/');
            }
            name
        })
        .collect();
    if names.is_empty() {
        return Some(vec!["empty".to_string()]);
    }
    // Hidden ones last.
    names.sort_by_cached_key(|name| (name.starts_with('.'), name.to_lowercase()));
    if names.len() > max_lines {
        let shown = max_lines.saturating_sub(1);
        let rest = names.len() - shown;
        let more = if names.len() == MAX_ENTRIES { "+" } else { "" };
        names.truncate(shown);
        names.push(format!("… {rest}{more} more"));
    }
    Some(names)
}

async fn branch_lines(repo: &Path, name: &str) -> Option<Vec<String>> {
    const FIELDS: [&str; 6] = [
        "%(contents:subject)",
        "%(objectname:short)",
        "%(authorname)",
        "%(committerdate:relative)",
        "%(upstream:short)",
        "%(upstream:track,nobracket)",
    ];
    let format = format!("--format={}", FIELDS.join("%00"));
    let local = format!("refs/heads/{name}");
    let remote = format!("refs/remotes/{name}");
    let args = ["for-each-ref", "--count=1", &format, &local, &remote];
    let output = git(repo, &args).await.ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout);
    let fields: Vec<&str> = line.lines().next()?.split('\0').collect();
    let [subject, hash, author, date, upstream, track] = fields[..] else {
        return None;
    };
    let mut lines = vec![subject.to_string(), format!("{hash} · {author} · {date}")];
    if !upstream.is_empty() {
        let track = if track.is_empty() {
            "up to date"
        } else {
            track
        };
        lines.push(format!("{upstream}: {track}"));
    }
    Some(lines)
}

fn human_size(bytes: u64) -> String {
    let mut size = bytes as f64;
    let mut unit = "B";
    for larger in ["kB", "MB", "GB", "TB"] {
        if size < 999.5 {
            break;
        }
        size /= 1000.0;
        unit = larger;
    }
    if unit == "B" || size >= 99.5 {
        format!("{size:.0} {unit}")
    } else {
        format!("{size:.1} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: PreviewKinds = PreviewKinds {
        files: true,
        directories: true,
        branches: true,
    };

    async fn preview_file(content: &[u8]) -> Vec<String> {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, content).unwrap();
        PreviewTarget::File(path).load(3).await
    }

    #[tokio::test]
    async fn a_file_shows_its_first_lines_without_anything_a_terminal_acts_on() {
        assert_eq!(
            preview_file(b"a\tb\r\n\x1b]0;evil\x07\x1b[2Jx\xc2\x9b1m\n\xe2\x80\xaeabc\nfour\n")
                .await,
            ["a   b", "]0;evil[2Jx1m", "abc"]
        );
        assert_eq!(preview_file(b"").await, ["empty"]);
    }

    #[tokio::test]
    async fn a_binary_file_shows_its_size() {
        assert_eq!(preview_file(b"\x7fELF\0\0").await, ["binary, 6 B"]);
        assert_eq!(preview_file(&[0xff; 2_400_000]).await, ["binary, 2.4 MB"]);
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(999_999), "1.0 MB");
    }

    #[tokio::test]
    async fn text_cut_off_within_a_character_is_still_text() {
        let long = "é".repeat(MAX_FILE_BYTES as usize);
        let lines = preview_file(format!("x{long}").as_bytes()).await;
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].chars().count(), MAX_LINE_CHARS);
    }

    #[tokio::test]
    async fn only_regular_files_are_read() {
        let dir = tempfile::TempDir::new().unwrap();
        let fifo = dir.path().join("fifo");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        for path in [fifo, "/dev/zero".into(), dir.path().join("missing")] {
            let load = PreviewTarget::File(path.clone()).load(3);
            let lines = tokio::time::timeout(Duration::from_secs(1), load).await;
            assert_eq!(lines, Ok(Vec::new()), "{path:?}");
        }
    }

    #[tokio::test]
    async fn a_directory_shows_its_entries_and_how_many_are_left() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = PreviewTarget::Directory(dir.path().to_path_buf());
        assert_eq!(target.clone().load(4).await, ["empty"]);
        for name in [".hidden", "b\x1b[31m", "C", "d", "e"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        std::fs::create_dir(dir.path().join("a")).unwrap();
        assert_eq!(
            target.clone().load(4).await,
            ["a/", "b[31m", "C", "… 3 more"]
        );
        assert_eq!(target.load(9).await.last().unwrap(), ".hidden");
    }

    #[tokio::test]
    async fn a_branch_shows_its_last_commit_and_upstream() {
        let dir = tempfile::TempDir::new().unwrap();
        let run = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(["-c", "user.name=Ann", "-c", "user.email=a@example.com"])
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
        };
        let commit = |subject| run(&["commit", "--allow-empty", "-m", subject]);
        run(&["init", "-b", "main"]);
        commit("first");
        run(&["checkout", "-b", "feat/x", "--track"]);
        let load = |name: &str| {
            let suggestion = Suggestion {
                text: name.into(),
                kind: SuggestionKind::GitBranch,
                ..Default::default()
            };
            PreviewTarget::of(&suggestion, dir.path(), ALL)
                .unwrap()
                .load(5)
        };
        assert_eq!(load("feat/x").await[2], "main: up to date");
        commit("second");
        let lines = load("feat/x").await;
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0], "second");
        assert!(lines[1].contains(" · Ann · "), "{lines:?}");
        assert_eq!(lines[2], "main: ahead 1");
        assert_eq!(load("main").await.len(), 2);
        assert_eq!(load("missing").await, Vec::<String>::new());
    }

    #[test]
    fn only_enabled_kinds_have_a_target() {
        let row = |kind| Suggestion {
            text: "x".into(),
            kind,
            ..Default::default()
        };
        let cwd = Path::new("/w");
        let of = |kind, kinds| PreviewTarget::of(&row(kind), cwd, kinds);
        assert_eq!(
            of(SuggestionKind::FilePath, ALL),
            Some(PreviewTarget::File("/w/x".into()))
        );
        assert_eq!(of(SuggestionKind::Flag, ALL), None);
        for kind in [
            SuggestionKind::FilePath,
            SuggestionKind::Directory,
            SuggestionKind::GitBranch,
        ] {
            assert!(of(kind, ALL).is_some());
            assert_eq!(of(kind, PreviewKinds::default()), None);
        }
    }
}
