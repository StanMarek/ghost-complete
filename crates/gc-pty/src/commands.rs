//! Turns what the shell reports about commands into log records.

use std::path::PathBuf;
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result};
use gc_config::HistoryConfig;
use gc_parser::CommandEvent;
use gc_suggest::command_log::{CommandLog, CommandRecord};
use regex::Regex;

/// 128 random bits. `None`, and so no command reports, if the system can't
/// provide them.
pub(crate) fn new_nonce() -> Option<String> {
    let mut bytes = [0u8; 16];
    // SAFETY: the pointer and length describe `bytes`.
    let failed = unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } != 0;
    if failed {
        tracing::warn!(
            "commands won't be recorded: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The regex in `history.ignore`. Empty for none.
pub fn parse_ignore_pattern(pattern: &str) -> Result<Option<Regex>> {
    if pattern.is_empty() {
        return Ok(None);
    }
    Regex::new(pattern)
        .map(Some)
        .context("invalid history.ignore")
}

struct Running {
    line: String,
    dir: PathBuf,
    since: Instant,
    at: u64,
}

pub(crate) struct Recorded {
    pub(crate) record: CommandRecord,
    /// The log was empty: the user may have deleted it.
    pub(crate) is_first: bool,
}

#[derive(Default)]
pub(crate) struct CommandRecorder {
    /// `None` when recording is off.
    log: Option<CommandLog>,
    ignore: Option<Regex>,
    running: Option<Running>,
}

impl CommandRecorder {
    pub(crate) fn new(ignore: Option<Regex>, log: Option<CommandLog>) -> Self {
        Self {
            log,
            ignore,
            running: None,
        }
    }

    pub(crate) fn from_config(config: &HistoryConfig) -> Result<Self> {
        let ignore = parse_ignore_pattern(&config.ignore)?;
        let log = config.record.then(CommandLog::open_default).flatten();
        Ok(Self::new(ignore, log))
    }

    pub(crate) fn is_on(&self) -> bool {
        self.log.is_some()
    }

    /// The command that finished, already in the log.
    ///
    /// A start always replaces the one before: its end never came because
    /// `exec` replaced the shell.
    pub(crate) fn observe(&mut self, event: CommandEvent) -> Option<Recorded> {
        let log = self.log.as_ref()?;
        match event {
            CommandEvent::Started { line, cwd } => {
                let ignored = self.ignore.as_ref().is_some_and(|re| re.is_match(&line));
                self.running = cwd.filter(|_| !ignored).map(|dir| Running {
                    line,
                    dir,
                    since: Instant::now(),
                    at: SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                });
                None
            }
            CommandEvent::Finished { status } => {
                let running = self.running.take()?;
                let record = CommandRecord {
                    at: running.at,
                    dir: running.dir.into_os_string().into_string().ok()?,
                    line: running.line,
                    status,
                    duration_ms: running.since.elapsed().as_millis() as u64,
                    session: std::process::id(),
                };
                let is_first = log.append(&record).unwrap_or_else(|e| {
                    tracing::warn!("can't record a command: {e:#}");
                    false
                });
                Some(Recorded { record, is_first })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorder(dir: &tempfile::TempDir, ignore: &str) -> CommandRecorder {
        CommandRecorder::new(
            parse_ignore_pattern(ignore).unwrap(),
            Some(CommandLog::in_dir(dir.path().into())),
        )
    }

    fn start(line: &str) -> CommandEvent {
        CommandEvent::Started {
            line: line.into(),
            cwd: Some("/work".into()),
        }
    }

    fn logged(dir: &tempfile::TempDir) -> Vec<(String, i32)> {
        CommandLog::in_dir(dir.path().into())
            .load()
            .into_iter()
            .map(|r| (r.line, r.status))
            .collect()
    }

    #[test]
    fn a_start_and_an_end_make_a_record() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut recorder = recorder(&dir, "");
        let end = |status| CommandEvent::Finished { status };
        assert!(recorder.observe(end(0)).is_none());
        assert!(recorder.observe(start("exec zsh")).is_none());
        recorder.observe(start("make"));
        std::thread::sleep(std::time::Duration::from_millis(5));
        let record = recorder.observe(end(2)).unwrap().record;
        assert_eq!((record.dir.as_str(), record.status), ("/work", 2));
        assert!(record.duration_ms >= 5);
        assert!(record.at > 1_700_000_000);
        assert!(recorder.observe(end(0)).is_none());
        assert_eq!(logged(&dir), [("make".to_string(), 2)]);
    }

    #[test]
    fn an_ignored_command_is_not_recorded() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut recorder = recorder(&dir, "(?i)token");
        for line in ["ls", "export TOKEN=x"] {
            recorder.observe(start(line));
            recorder.observe(CommandEvent::Finished { status: 0 });
        }
        assert_eq!(logged(&dir), [("ls".to_string(), 0)]);
        assert!(parse_ignore_pattern("(").is_err());
    }

    #[test]
    fn nothing_is_recorded_when_that_is_off() {
        let recorder = CommandRecorder::from_config(&HistoryConfig {
            record: false,
            ..Default::default()
        });
        assert!(!recorder.unwrap().is_on());
    }

    #[test]
    fn nonces_are_long_and_differ() {
        let (a, b) = (new_nonce().unwrap(), new_nonce().unwrap());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }
}
