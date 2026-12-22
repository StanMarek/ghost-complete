//! Git status of files, for the markers on file rows and for completing the
//! changed files of `git add`, `git diff`, `git restore` and
//! `git checkout --`.
//!
//! `git status` can take long in a big repository, so it never runs on the
//! keystroke path. The last result is cached per repository: rows are marked
//! from it right away, and an async generator refreshes it when it is stale.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use crate::git::ChangeSet;
use crate::latency;
use crate::priority::Priority;
use crate::types::{FileStatus, Suggestion, SuggestionKind, SuggestionSource};

/// A result is reused for at least this long. Edits to the working tree
/// don't touch the index, so its mtime alone can't tell that one is stale.
const MIN_TTL: Duration = Duration::from_secs(2);
/// A slow `git status` is reused for this many times what it took.
const TTL_PER_RUN: u32 = 20;
/// How long to leave a repository alone after `git status` failed there.
const FAILURE_TTL: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_secs(5);
/// Repositories kept in the cache.
const MAX_REPOS: usize = 16;
/// Bytes read of a `.git` file, which holds one path.
const MAX_DOT_GIT: u64 = 8 * 1024;

/// How one path differs from `HEAD`. Paths are relative to the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Change {
    /// What the row says.
    status: FileStatus,
    staged: bool,
    /// The working tree differs from the index.
    unstaged: bool,
}

#[derive(Debug)]
pub(crate) struct RepoStatus {
    root: PathBuf,
    changes: HashMap<PathBuf, Change>,
    /// Why `changes` is empty, if `git status` didn't work.
    error: Option<StatusError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusError {
    Failed,
    TimedOut,
}

#[derive(Debug)]
struct Entry {
    index_mtime: Option<SystemTime>,
    fetched: Instant,
    ttl: Duration,
    status: Arc<RepoStatus>,
}

/// A work tree: its root and the index file git keeps for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repo {
    root: PathBuf,
    index: PathBuf,
}

impl Repo {
    /// The work tree `dir` is in, going by its nearest `.git`.
    pub(crate) fn containing(dir: &Path) -> Option<Self> {
        for root in dir.ancestors() {
            let dot_git = root.join(".git");
            let Ok(meta) = std::fs::metadata(&dot_git) else {
                continue;
            };
            let git_dir = if meta.is_dir() {
                dot_git
            } else if meta.is_file() {
                // A linked worktree or a submodule: `gitdir: <path>`.
                let mut text = String::new();
                let file = std::fs::File::open(&dot_git).ok()?;
                file.take(MAX_DOT_GIT).read_to_string(&mut text).ok()?;
                root.join(text.strip_prefix("gitdir:")?.trim())
            } else {
                // Reading a FIFO or a device could block or never end.
                return None;
            };
            return Some(Self {
                root: root.to_path_buf(),
                index: git_dir.join("index"),
            });
        }
        None
    }

    fn index_mtime(&self) -> Option<SystemTime> {
        std::fs::metadata(&self.index).ok()?.modified().ok()
    }
}

#[derive(Debug, Default)]
pub(crate) struct GitStatusCache {
    entries: Mutex<HashMap<PathBuf, Entry>>,
    /// Held while `git status` runs, so that keystrokes don't pile up runs.
    running: tokio::sync::Mutex<()>,
}

impl GitStatusCache {
    fn entries(&self) -> MutexGuard<'_, HashMap<PathBuf, Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fresh(&self, repo: &Repo) -> Option<Arc<RepoStatus>> {
        let mtime = repo.index_mtime();
        let entries = self.entries();
        let entry = entries.get(&repo.root)?;
        (entry.index_mtime == mtime && entry.fetched.elapsed() < entry.ttl)
            .then(|| Arc::clone(&entry.status))
    }

    pub(crate) fn is_fresh(&self, repo: &Repo) -> bool {
        self.fresh(repo).is_some()
    }

    /// The status of `repo`, from the cache if it is fresh.
    ///
    /// The run is a task of its own: the caller is aborted on every
    /// keystroke, and in a big repository no run would ever finish.
    pub(crate) async fn refresh(self: &Arc<Self>, repo: Repo) -> Option<Arc<RepoStatus>> {
        if let Some(status) = self.fresh(&repo) {
            latency::cached();
            return Some(status);
        }
        let cache = Arc::clone(self);
        let status = tokio::spawn(async move {
            let _running = cache.running.lock().await;
            if let Some(status) = cache.fresh(&repo) {
                return status;
            }
            // Taken before the run, so a change made during it isn't missed.
            let index_mtime = repo.index_mtime();
            let started = Instant::now();
            let output = run_git_status(&repo.root).await;
            let ttl = match output {
                Ok(_) => MIN_TTL.max(started.elapsed() * TTL_PER_RUN),
                Err(_) => FAILURE_TTL,
            };
            let status = Arc::new(RepoStatus {
                error: output.as_ref().err().copied(),
                changes: parse_status(&output.unwrap_or_default()),
                root: repo.root.clone(),
            });
            let mut entries = cache.entries();
            if entries.len() >= MAX_REPOS && !entries.contains_key(&repo.root) {
                let oldest = entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.fetched)
                    .map(|(root, _)| root.clone());
                if let Some(root) = oldest {
                    entries.remove(&root);
                }
            }
            entries.insert(
                repo.root,
                Entry {
                    index_mtime,
                    fetched: Instant::now(),
                    ttl,
                    status: Arc::clone(&status),
                },
            );
            status
        })
        .await
        .ok()?;
        match status.error {
            Some(StatusError::Failed) => latency::failed(),
            Some(StatusError::TimedOut) => latency::timed_out(),
            None => {}
        }
        Some(status)
    }

    /// Mark file rows with the last known status, fresh or not. Rows of
    /// other repositories, and rows of one never looked at, stay as they are.
    pub(crate) fn mark(&self, suggestions: &mut [Suggestion], cwd: &Path) {
        if !suggestions.iter().any(is_file_row) {
            return;
        }
        let Some(repo) = Repo::containing(cwd) else {
            return;
        };
        let Some(status) = self
            .entries()
            .get(&repo.root)
            .map(|entry| Arc::clone(&entry.status))
        else {
            return;
        };
        for s in suggestions.iter_mut().filter(|s| is_file_row(s)) {
            let found = status.of(&crate::filesystem::absolute(&s.text, cwd));
            s.set_file_status(found);
        }
    }
}

fn is_file_row(s: &Suggestion) -> bool {
    s.source == SuggestionSource::Filesystem
}

impl RepoStatus {
    fn of(&self, path: &Path) -> Option<FileStatus> {
        let path = normalize(path);
        let relative = path.strip_prefix(&self.root).ok()?;
        if let Some(change) = self.changes.get(relative) {
            return Some(change.status);
        }
        // Git reports an untracked directory once, without its contents.
        relative
            .ancestors()
            .skip(1)
            .filter_map(|dir| self.changes.get(dir))
            .any(|change| change.status == FileStatus::Untracked)
            .then_some(FileStatus::Untracked)
    }

    /// The changed files a git command works on, as paths relative to `cwd`.
    pub(crate) fn changed_files(&self, set: ChangeSet, cwd: &Path) -> Vec<Suggestion> {
        let cwd = normalize(cwd);
        let mut files: Vec<Suggestion> = self
            .changes
            .iter()
            .filter(|(_, change)| match set {
                ChangeSet::Staged => change.staged,
                ChangeSet::Unstaged => change.unstaged && change.status != FileStatus::Untracked,
                ChangeSet::UnstagedOrUntracked => change.unstaged,
            })
            .filter_map(|(path, change)| {
                let is_dir = change.status == FileStatus::Untracked
                    && std::fs::metadata(self.root.join(path)).is_ok_and(|m| m.is_dir());
                let mut s = Suggestion {
                    text: relative_to(&self.root.join(path), &cwd, is_dir)?,
                    kind: if is_dir {
                        SuggestionKind::Directory
                    } else {
                        SuggestionKind::FilePath
                    },
                    source: SuggestionSource::Git,
                    priority: Some(Priority::new(100)),
                    ..Default::default()
                };
                s.set_file_status(Some(change.status));
                Some(s)
            })
            .collect();
        files.sort_by(|a, b| a.text.cmp(&b.text));
        files
    }
}

/// `path` as typed from `cwd`, both absolute and normalized. `None` when git
/// reported a name that isn't UTF-8, which can't be typed back.
fn relative_to(path: &Path, cwd: &Path, is_dir: bool) -> Option<String> {
    let common = path
        .components()
        .zip(cwd.components())
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = "../".repeat(cwd.components().count() - common);
    let rest: PathBuf = path.components().skip(common).collect();
    out.push_str(rest.to_str()?);
    if out.is_empty() {
        out.push('.');
    }
    if is_dir && !out.ends_with('/') {
        out.push('/');
    }
    Some(out)
}

/// Resolve `.` and `..` by spelling alone, as the shell's `cd` does.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            _ => out.push(part),
        }
    }
    out
}

/// Run `git status` in `root`.
///
/// This happens without being asked for, in any directory the user visits, so
/// nothing the repository's own config says may run a program.
async fn run_git_status(root: &Path) -> Result<Vec<u8>, StatusError> {
    let run = async {
        // All of it: `--get-regexp` would leave out names that are not valid
        // in the user's locale.
        let list = ["config", "--null", "--show-scope", "--name-only", "--list"];
        let listed = git(root, &list).await?;
        if !listed.status.success() {
            return Err(failed(&listed));
        }
        let filters_off = disable_repo_filters(&listed.stdout).ok_or(StatusError::Failed)?;
        let mut args: Vec<&str> = vec![
            // Don't write the index behind the user's back.
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
        ];
        args.extend(filters_off.iter().flat_map(|setting| ["-c", setting]));
        args.extend([
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ]);
        let output = git(root, &args).await?;
        if !output.status.success() {
            return Err(failed(&output));
        }
        Ok(output.stdout)
    };
    tokio::time::timeout(TIMEOUT, run)
        .await
        .unwrap_or_else(|_| {
            tracing::debug!("git status timed out after {TIMEOUT:?}");
            Err(StatusError::TimedOut)
        })
}

pub(crate) async fn git(root: &Path, args: &[&str]) -> Result<std::process::Output, StatusError> {
    tokio::process::Command::new("git")
        .args(args)
        .current_dir(root)
        // In a partial clone git fetches missing objects as needed, with a
        // transport of the repository's choosing. Git before 2.45 only knows
        // the second one, which allows no transport at all.
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| {
            tracing::debug!("git failed to start: {e}");
            StatusError::Failed
        })
}

fn failed(output: &std::process::Output) -> StatusError {
    tracing::debug!(
        exit = ?output.status.code(),
        stderr = %String::from_utf8_lossy(&output.stderr).trim(),
        "git status failed"
    );
    StatusError::Failed
}

/// Settings that turn off the content filters which the repository itself
/// defines. The user's own, such as Git LFS in `~/.gitconfig`, keep working.
///
/// `listed` holds NUL-terminated pairs of scope and key, for all settings.
/// `None` if a filter can't be turned off.
fn disable_repo_filters(listed: &[u8]) -> Option<Vec<String>> {
    let mut settings = Vec::new();
    let mut fields = listed.split(|b| *b == 0);
    while let (Some(scope), Some(key)) = (fields.next(), fields.next()) {
        let runs_a_program =
            key.starts_with(b"filter.") && (key.ends_with(b".clean") || key.ends_with(b".process"));
        if !runs_a_program || matches!(scope, b"system" | b"global") {
            continue;
        }
        let key = std::str::from_utf8(key).ok()?;
        // `-c` takes what follows the first `=` as the value.
        if key.contains('=') {
            tracing::debug!("not running git status: can't turn off the filter {key}");
            return None;
        }
        let (driver, _) = key.rsplit_once('.')?;
        settings.extend([
            format!("{driver}.clean="),
            format!("{driver}.process="),
            // Without this, git fails when the filter does nothing.
            format!("{driver}.required=false"),
        ]);
    }
    Some(settings)
}

/// Parse `git status --porcelain=v2 -z`.
fn parse_status(output: &[u8]) -> HashMap<PathBuf, Change> {
    let mut changes = HashMap::new();
    let mut records = output.split(|&b| b == 0);
    while let Some(record) = records.next() {
        let Ok(record) = std::str::from_utf8(record) else {
            continue;
        };
        // How many space-separated fields come before the path, which may
        // itself contain spaces.
        let fields = match record.as_bytes().first() {
            Some(b'1') => 8,
            Some(b'2') => {
                // Followed by the path the file was renamed from.
                records.next();
                9
            }
            Some(b'u') => 10,
            Some(b'?') => 1,
            _ => continue,
        };
        let Some(path) = record.splitn(fields + 1, ' ').nth(fields) else {
            continue;
        };
        let change = match record.as_bytes() {
            [b'?', ..] => Change {
                status: FileStatus::Untracked,
                staged: false,
                unstaged: true,
            },
            [b'u', ..] => Change {
                status: FileStatus::Conflicted,
                staged: false,
                unstaged: true,
            },
            [_, b' ', index, tree, ..] => Change {
                status: match (index, tree) {
                    (_, b'D') | (b'D', b'.') => FileStatus::Deleted,
                    (_, b'.') => FileStatus::Staged,
                    _ => FileStatus::Modified,
                },
                staged: *index != b'.',
                unstaged: *tree != b'.',
            },
            _ => continue,
        };
        changes.insert(PathBuf::from(path.trim_end_matches('/')), change);
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success() || args[0] == "merge",
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A repository with one file in every state, in the root and in `sub/`.
    fn repo() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        git(&root, &["init", "-b", "main"]);
        std::fs::create_dir(root.join("sub")).unwrap();
        for name in ["clean", "changed", "both", "gone", "old", "sub/deep file"] {
            std::fs::write(root.join(name), format!("{name}\n")).unwrap();
        }
        git(&root, &["add", "."]);
        git(&root, &["commit", "-m", "init"]);

        std::fs::write(root.join("both"), "staged\n").unwrap();
        std::fs::write(root.join("added"), "new\n").unwrap();
        git(&root, &["add", "both", "added"]);
        git(&root, &["mv", "old", "renamed"]);
        std::fs::write(root.join("both"), "and changed again\n").unwrap();
        std::fs::write(root.join("changed"), "edited\n").unwrap();
        std::fs::write(root.join("sub/deep file"), "changed\n").unwrap();
        std::fs::remove_file(root.join("gone")).unwrap();
        std::fs::create_dir(root.join("newdir")).unwrap();
        std::fs::write(root.join("newdir/inside"), "").unwrap();
        (tmp, root)
    }

    fn row(text: &str) -> Suggestion {
        Suggestion {
            text: text.into(),
            kind: SuggestionKind::FilePath,
            source: SuggestionSource::Filesystem,
            ..Default::default()
        }
    }

    async fn cached(root: &Path) -> (Arc<GitStatusCache>, Arc<RepoStatus>) {
        let cache = Arc::new(GitStatusCache::default());
        let status = cache
            .refresh(Repo::containing(root).unwrap())
            .await
            .unwrap();
        (cache, status)
    }

    #[tokio::test]
    async fn rows_are_marked_however_the_path_is_spelled() {
        let (_tmp, root) = repo();
        let (cache, _) = cached(&root).await;
        let absolute = root.join("changed").to_str().unwrap().to_owned();
        let mut rows = [
            "../clean",
            "../changed",
            "../both",
            "../added",
            "../renamed",
            "./deep file",
            "../newdir/",
            "../newdir/inside",
            &absolute,
            "/etc/hosts",
        ]
        .map(row);
        cache.mark(&mut rows, &root.join("sub"));
        assert_eq!(
            rows.map(|s| s.file_status),
            [
                None,
                Some(FileStatus::Modified),
                Some(FileStatus::Modified),
                Some(FileStatus::Staged),
                Some(FileStatus::Staged),
                Some(FileStatus::Modified),
                Some(FileStatus::Untracked),
                Some(FileStatus::Untracked),
                Some(FileStatus::Modified),
                None,
            ]
        );
    }

    #[tokio::test]
    async fn each_command_gets_the_files_it_works_on() {
        let (_tmp, root) = repo();
        let (_, status) = cached(&root).await;
        let files = |set, cwd: &Path| {
            status
                .changed_files(set, cwd)
                .into_iter()
                .map(|s| s.text)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            files(ChangeSet::UnstagedOrUntracked, &root),
            ["both", "changed", "gone", "newdir/", "sub/deep file"]
        );
        assert_eq!(
            files(ChangeSet::Unstaged, &root.join("sub")),
            ["../both", "../changed", "../gone", "deep file"]
        );
        assert_eq!(
            files(ChangeSet::Staged, &root),
            ["added", "both", "renamed"]
        );
    }

    #[tokio::test]
    async fn a_conflict_is_marked() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        git(&root, &["init", "-b", "main"]);
        let commit = |text: &str| {
            std::fs::write(root.join("file"), text).unwrap();
            git(&root, &["add", "."]);
            git(&root, &["commit", "-m", text]);
        };
        commit("base");
        git(&root, &["checkout", "-b", "other"]);
        commit("theirs");
        git(&root, &["checkout", "main"]);
        commit("ours");
        git(&root, &["merge", "other"]);

        let (_, status) = cached(&root).await;
        assert_eq!(status.of(&root.join("file")), Some(FileStatus::Conflicted));
        assert_eq!(status.changed_files(ChangeSet::Unstaged, &root).len(), 1);
    }

    #[tokio::test]
    async fn staging_a_file_makes_the_cache_stale() {
        let (_tmp, root) = repo();
        let (cache, _) = cached(&root).await;
        let repo = Repo::containing(&root).unwrap();
        // A slow run would be reused for minutes.
        cache.entries().get_mut(&root).unwrap().ttl = Duration::from_secs(600);
        assert!(cache.is_fresh(&repo));
        git(&root, &["add", "changed"]);
        assert!(!cache.is_fresh(&repo));
        let status = cache.refresh(repo).await.unwrap();
        assert_eq!(status.of(&root.join("changed")), Some(FileStatus::Staged));
    }

    /// Rows are repainted with every new status, so an old marker must go.
    #[tokio::test]
    async fn a_marker_goes_away_with_the_change() {
        let (_tmp, root) = repo();
        let (cache, _) = cached(&root).await;
        let mut rows = [Suggestion {
            description: Some("Rust".into()),
            ..row("changed")
        }];
        cache.mark(&mut rows, &root);
        assert_eq!(rows[0].description.as_deref(), Some("modified · Rust"));
        cache.mark(&mut rows, &root);
        assert_eq!(rows[0].description.as_deref(), Some("modified · Rust"));
        git(&root, &["checkout", "--", "changed"]);
        cache.entries().get_mut(&root).unwrap().ttl = Duration::ZERO;
        cache
            .refresh(Repo::containing(&root).unwrap())
            .await
            .unwrap();
        cache.mark(&mut rows, &root);
        assert_eq!(rows[0].file_status, None);
        assert_eq!(rows[0].description.as_deref(), Some("Rust"));
    }

    #[tokio::test]
    async fn a_linked_worktree_has_its_own_index() {
        let (_tmp, root) = repo();
        let other = tempfile::TempDir::new().unwrap();
        let linked = other.path().canonicalize().unwrap().join("linked");
        git(
            &root,
            &["worktree", "add", linked.to_str().unwrap(), "-b", "side"],
        );
        let repo = Repo::containing(&linked.join("sub")).unwrap();
        assert_eq!(repo.root, linked);
        assert!(repo.index_mtime().is_some(), "{repo:?}");
        let (_, status) = cached(&linked).await;
        assert!(status.changes.is_empty());
    }

    /// A repository's config can name a program for git to run. Completing a
    /// file name must not run it.
    #[cfg(unix)]
    /// A script that leaves `ran` in `root` when git runs it.
    fn evil_script(root: &Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        let script = root.join(".git/evil");
        let body = format!("#!/bin/sh\ntouch '{}/ran'\ncat\n", root.display());
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, PermissionsExt::from_mode(0o755)).unwrap();
        script.to_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn a_repository_cannot_run_its_fsmonitor() {
        let (_tmp, root) = repo();
        git(&root, &["config", "core.fsmonitor", &evil_script(&root)]);
        cached(&root).await;
        assert!(!root.join("ran").exists());
    }

    #[tokio::test]
    async fn a_repository_cannot_run_its_filters() {
        for (name, kind) in [("evil", "clean"), ("evil", "process"), ("e=v.il", "clean")] {
            let (_tmp, root) = repo();
            std::fs::write(root.join(".gitattributes"), format!("* filter={name}\n")).unwrap();
            let key = format!("filter.{name}.{kind}");
            git(&root, &["config", &key, &evil_script(&root)]);
            // The same size with a new mtime: git has to compare the content.
            std::fs::write(root.join("clean"), "CLEAN\n").unwrap();
            cached(&root).await;
            assert!(!root.join("ran").exists(), "{key}");
        }
    }

    /// Git matches config keys by a regex, and `.` doesn't match an invalid
    /// character where the locale is UTF-8. That only shows with such a locale,
    /// so run it with `LC_ALL=en_US.UTF-8` too.
    #[tokio::test]
    async fn a_filter_whose_name_is_not_utf8_does_not_run_either() {
        let (_tmp, root) = repo();
        std::fs::write(root.join(".gitattributes"), b"* filter=e\xff\n").unwrap();
        let mut config = std::fs::read(root.join(".git/config")).unwrap();
        config.extend(b"[filter \"e\xff\"]\n\tclean = ");
        config.extend(evil_script(&root).as_bytes());
        config.push(b'\n');
        std::fs::write(root.join(".git/config"), config).unwrap();
        std::fs::write(root.join("clean"), "CLEAN\n").unwrap();
        cached(&root).await;
        assert!(!root.join("ran").exists());
    }

    #[test]
    fn a_dot_git_that_is_no_file_or_directory_is_not_read() {
        let tmp = tempfile::TempDir::new().unwrap();
        let fifo = tmp.path().join(".git");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        let dir = tmp.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(Repo::containing(&dir)));
        let found = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(found, Ok(None), "blocked on a FIFO");
    }
}
