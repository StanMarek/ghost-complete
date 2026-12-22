//! The commands the user ran: a log on disk that ranking learns from.
//!
//! One JSON object per line, appended by every running session. When the file
//! gets too big it becomes the previous one, and the one before that is
//! dropped. It holds the user's command lines, so only they may read it, and
//! nothing here logs one.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const FILE: &str = "commands.jsonl";
const PREVIOUS_FILE: &str = "commands.1.jsonl";
/// Around 7,000 commands.
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRecord {
    /// When it started, in seconds since the Unix epoch.
    pub at: u64,
    pub dir: String,
    pub line: String,
    pub status: i32,
    pub duration_ms: u64,
    /// The proxy's process ID, which tells sessions apart.
    #[serde(default)]
    pub session: u32,
}

/// Without the directory and the command line.
impl std::fmt::Debug for CommandRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandRecord")
            .field("at", &self.at)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct CommandLog {
    dir: PathBuf,
    max_bytes: u64,
}

impl CommandLog {
    /// The log in Ghost Complete's state directory. `None` without a home
    /// directory.
    pub fn open_default() -> Option<Self> {
        gc_config::state_dir().map(Self::in_dir)
    }

    pub fn in_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            max_bytes: MAX_BYTES,
        }
    }

    /// Returns whether this is the first record, because there was no log yet
    /// or [`forget`] deleted it.
    pub fn append(&self, record: &CommandRecord) -> Result<bool> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("can't create {}", self.dir.display()))?;
        let mut file = self.lock_current()?;
        let is_first = file.metadata()?.len() == 0 && !self.dir.join(PREVIOUS_FILE).exists();
        if file.metadata()?.len() + line.len() as u64 > self.max_bytes {
            std::fs::rename(self.dir.join(FILE), self.dir.join(PREVIOUS_FILE))?;
            file = self.lock_current()?;
        }
        // At once, so that a reader never sees half of it.
        file.write_all(&line)?;
        Ok(is_first)
    }

    /// Open and lock the current file. Another session may replace it between
    /// the two.
    fn lock_current(&self) -> Result<File> {
        let path = self.dir.join(FILE);
        loop {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)
                .with_context(|| format!("can't open {}", path.display()))?;
            file.lock()?;
            let is_current = std::fs::metadata(&path)
                .is_ok_and(|current| file.metadata().is_ok_and(|own| own.ino() == current.ino()));
            if is_current {
                return Ok(file);
            }
        }
    }

    /// All records, oldest first. Lines that can't be read are skipped.
    pub fn load(&self) -> Vec<CommandRecord> {
        [PREVIOUS_FILE, FILE]
            .iter()
            .filter_map(|name| std::fs::read(self.dir.join(name)).ok())
            .flat_map(|bytes| {
                bytes
                    .split(|b| *b == b'\n')
                    .filter_map(|line| serde_json::from_slice(line).ok())
                    .collect::<Vec<CommandRecord>>()
            })
            .collect()
    }
}

/// Delete everything Ghost Complete has learned from what the user runs and
/// accepts. Returns the files that were there.
pub fn forget() -> Result<Vec<PathBuf>> {
    let state = gc_config::state_dir().into_iter();
    let files = state
        .flat_map(|dir| [dir.join(FILE), dir.join(PREVIOUS_FILE)])
        .chain(crate::frecency::files());
    delete(files)
}

fn delete(files: impl Iterator<Item = PathBuf>) -> Result<Vec<PathBuf>> {
    let mut deleted = Vec::new();
    for file in files {
        match std::fs::remove_file(&file) {
            Ok(()) => deleted.push(file),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("can't delete {}", file.display()));
            }
        }
    }
    Ok(deleted)
}

/// Whether `path` was there before and is gone now, because of [`forget`].
pub(crate) fn was_forgotten(path: &Path, existed: bool) -> bool {
    existed && matches!(path.try_exists(), Ok(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn record(line: &str) -> CommandRecord {
        CommandRecord {
            at: 1,
            dir: "/work".into(),
            line: line.into(),
            status: 0,
            duration_ms: 5,
            session: 1,
        }
    }

    fn lines(log: &CommandLog) -> Vec<String> {
        log.load().into_iter().map(|r| r.line).collect()
    }

    #[test]
    fn records_come_back_in_order_and_only_the_user_can_read_them() {
        let tmp = TempDir::new().unwrap();
        let log = CommandLog::in_dir(tmp.path().join("state"));
        assert!(log.load().is_empty());
        assert!(log.append(&record("echo 'a\nb'")).unwrap());
        assert!(!log.append(&record("ls")).unwrap());
        assert_eq!(log.load()[0], record("echo 'a\nb'"));
        assert_eq!(lines(&log), ["echo 'a\nb'", "ls"]);
        let mode = std::fs::metadata(tmp.path().join("state").join(FILE))
            .unwrap()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_broken_line_does_not_hide_the_others() {
        let tmp = TempDir::new().unwrap();
        let log = CommandLog::in_dir(tmp.path().into());
        log.append(&record("a")).unwrap();
        let mut file = OpenOptions::new()
            .append(true)
            .open(tmp.path().join(FILE))
            .unwrap();
        file.write_all(b"{\"at\":1,\xff\n").unwrap();
        log.append(&record("b")).unwrap();
        assert_eq!(lines(&log), ["a", "b"]);
    }

    #[test]
    fn a_full_file_replaces_the_previous_one() {
        let tmp = TempDir::new().unwrap();
        let log = CommandLog {
            dir: tmp.path().into(),
            max_bytes: 200,
        };
        for n in 0..20 {
            log.append(&record(&format!("cmd{n:02}"))).unwrap();
        }
        let kept = lines(&log);
        assert!(kept.len() >= 3 && kept.len() < 8, "{kept:?}");
        assert_eq!(kept.last().unwrap(), "cmd19");
        assert!(kept.is_sorted(), "{kept:?}");
        for file in [FILE, PREVIOUS_FILE] {
            assert!(std::fs::metadata(tmp.path().join(file)).unwrap().len() <= 200);
        }
    }

    #[test]
    fn sessions_that_rotate_at_the_same_time_lose_no_line_of_the_current_file() {
        let tmp = TempDir::new().unwrap();
        let log = CommandLog {
            dir: tmp.path().into(),
            max_bytes: 4000,
        };
        std::thread::scope(|scope| {
            for session in 0..4 {
                let log = &log;
                scope.spawn(move || {
                    for n in 0..100 {
                        log.append(&record(&format!("{session}-{n}"))).unwrap();
                    }
                });
            }
        });
        // A lost rotation would leave the previous file nearly empty.
        let previous = std::fs::metadata(tmp.path().join(PREVIOUS_FILE)).unwrap();
        assert!(previous.len() > 3500, "{}", previous.len());
        let raw = std::fs::read_to_string(tmp.path().join(PREVIOUS_FILE)).unwrap();
        assert!(raw
            .lines()
            .all(|l| serde_json::from_str::<CommandRecord>(l).is_ok()));
    }

    #[test]
    fn deleting_reports_what_was_there() {
        let tmp = TempDir::new().unwrap();
        let there = tmp.path().join("a");
        std::fs::write(&there, "").unwrap();
        let files = [there.clone(), tmp.path().join("b")];
        assert_eq!(
            delete(files.into_iter()).unwrap(),
            std::slice::from_ref(&there)
        );
        assert!(was_forgotten(&there, true));
        assert!(!was_forgotten(&there, false));
    }

    #[test]
    fn a_record_prints_without_the_command() {
        assert!(!format!("{:?}", record("secret")).contains("secret"));
    }
}
