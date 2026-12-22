//! Aliases that tools define in their own config: git's `alias.*`, cargo's
//! `[alias]` and `gh alias`.
//!
//! Reading them takes subprocesses and file reads, so a lookup never waits:
//! it returns what is cached for the directory and, when that wasn't checked
//! for a while, starts a background refresh for the next keystroke. A refresh
//! only stats the config files unless one changed or [`MAX_AGE`] has passed
//! (config files can include others, which aren't watched).
//!
//! A project's config files may come from someone else. They are only read
//! through [`read_config`], which neither blocks nor reads without limit, and
//! what they define is only ever looked up in a spec or shown.
//!
//! Aliases that run a shell command (`!cmd`) are listed, but never expanded
//! or executed.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use gc_buffer::CommandContext;

use crate::alias_expand::MAX_ALIAS_HOPS;
use crate::specs::{self, CompletionSpec};
use crate::types::{Suggestion, SuggestionKind, SuggestionSource};

/// How often a directory's aliases are checked for changes.
const RECHECK_AFTER: Duration = Duration::from_secs(1);
/// How long aliases are reused while the watched files stay the same.
const MAX_AGE: Duration = Duration::from_secs(30);
/// More than any real config file, or list of aliases, takes.
const MAX_BYTES: u64 = 1 << 20;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
/// Directories and projects to remember before starting over.
const MAX_CACHED: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Tool {
    Git,
    Cargo,
    Gh,
}

impl Tool {
    pub(crate) fn from_command(command: &str) -> Option<Self> {
        match command {
            "git" => Some(Self::Git),
            "cargo" => Some(Self::Cargo),
            "gh" => Some(Self::Gh),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolAlias {
    name: String,
    /// The definition, for display.
    definition: String,
    /// `None` when it can't be expanded: it runs a shell command or takes
    /// placeholders (`$1`).
    words: Option<Vec<String>>,
}

impl ToolAlias {
    fn new(name: &str, definition: &str, words: Option<Vec<String>>) -> Option<Self> {
        // Anything else can't be typed as a plain word.
        let plain = !name.is_empty()
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        plain.then(|| Self {
            name: name.to_string(),
            definition: definition.split_whitespace().collect::<Vec<_>>().join(" "),
            words: words.filter(|w| !w.is_empty()),
        })
    }

    fn from_line(name: &str, definition: &str) -> Option<Self> {
        let definition = definition.trim();
        let has_placeholder = definition
            .split('$')
            .skip(1)
            .any(|rest| rest.starts_with(|c: char| c.is_ascii_digit() || c == '@'));
        let words = if definition.starts_with('!') || has_placeholder {
            None
        } else {
            shlex::split(definition)
        };
        Self::new(name, definition, words)
    }

    fn suggestion(&self) -> Suggestion {
        Suggestion {
            text: self.name.clone(),
            description: Some(format!("alias → {}", self.definition)),
            kind: SuggestionKind::Subcommand,
            // Tool output, not a spec author's text.
            source: SuggestionSource::Provider,
            ..Default::default()
        }
    }
}

type Aliases = Arc<Vec<ToolAlias>>;
/// Size and mtime of each config file, `None` for one that can't be read.
type Fingerprint = Vec<(PathBuf, Option<(SystemTime, u64)>)>;

struct Checked {
    aliases: Aliases,
    at: Option<Instant>,
    refreshing: bool,
}

struct Loaded {
    aliases: Aliases,
    at: Instant,
    fingerprint: Fingerprint,
}

#[derive(Default)]
struct State {
    /// By directory, so that a lookup needs no I/O.
    checked: HashMap<(Tool, PathBuf), Checked>,
    /// By project root, shared by the directories below it.
    loaded: HashMap<(Tool, PathBuf), Loaded>,
}

/// Where the user's own config is. Injected so tests don't read the real one.
#[derive(Clone)]
pub(crate) struct UserConfig {
    /// Files git reads besides the repository's.
    git: Vec<PathBuf>,
    cargo_home: Option<PathBuf>,
    gh: Option<PathBuf>,
}

impl UserConfig {
    pub(crate) fn from_env() -> Self {
        let home = dirs::home_dir();
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let in_home = |dir: &str| home.as_ref().map(|h| h.join(dir));
        let config = var("XDG_CONFIG_HOME").or_else(|| in_home(".config"));
        let git = match var("GIT_CONFIG_GLOBAL") {
            Some(file) => vec![file],
            None => [
                config.as_ref().map(|c| c.join("git/config")),
                in_home(".gitconfig"),
            ]
            .into_iter()
            .flatten()
            .collect(),
        };
        Self {
            git,
            cargo_home: var("CARGO_HOME").or_else(|| in_home(".cargo")),
            gh: var("GH_CONFIG_DIR")
                .or_else(|| config.map(|c| c.join("gh")))
                .map(|dir| dir.join("config.yml")),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ToolAliases {
    state: Arc<Mutex<State>>,
    user: Arc<UserConfig>,
}

impl ToolAliases {
    pub(crate) fn new(user: UserConfig) -> Self {
        Self {
            state: Arc::default(),
            user: Arc::new(user),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The aliases known for `cwd`, refreshed in the background.
    pub(crate) fn get(&self, tool: Tool, cwd: &Path) -> Aliases {
        let mut state = self.lock();
        if state.checked.len() >= MAX_CACHED {
            state.checked.retain(|_, entry| entry.refreshing);
        }
        let entry = state
            .checked
            .entry((tool, cwd.to_path_buf()))
            .or_insert_with(|| Checked {
                aliases: Aliases::default(),
                at: None,
                refreshing: false,
            });
        let aliases = Arc::clone(&entry.aliases);
        let due = entry.at.is_none_or(|at| at.elapsed() >= RECHECK_AFTER);
        if due && !entry.refreshing {
            entry.refreshing = true;
            drop(state);
            let this = self.clone();
            let cwd = cwd.to_path_buf();
            let spawned = std::thread::Builder::new()
                .name("tool-aliases".into())
                .spawn({
                    let cwd = cwd.clone();
                    move || this.refresh(tool, cwd)
                });
            if let Err(e) = spawned {
                tracing::debug!("can't refresh aliases: {e}");
                if let Some(entry) = self.lock().checked.get_mut(&(tool, cwd)) {
                    entry.refreshing = false;
                }
            }
        }
        aliases
    }

    /// Read the aliases for `cwd` if needed and publish them. Blocks.
    fn refresh(&self, tool: Tool, cwd: PathBuf) {
        let (root, files) = config_files(tool, &cwd, &self.user);
        let fingerprint: Fingerprint = files
            .into_iter()
            .map(|file| {
                let stamp = std::fs::metadata(&file)
                    .ok()
                    .filter(|m| m.is_file())
                    .and_then(|m| Some((m.modified().ok()?, m.len())));
                (file, stamp)
            })
            .collect();

        let key = (tool, root);
        let fresh = self
            .lock()
            .loaded
            .get(&key)
            .filter(|l| l.at.elapsed() < MAX_AGE && l.fingerprint == fingerprint)
            .map(|l| Arc::clone(&l.aliases));
        let aliases = fresh.unwrap_or_else(|| {
            let aliases = Arc::new(match tool {
                Tool::Git => load_git(&cwd, &fingerprint, &self.user),
                Tool::Cargo => load_cargo(&fingerprint),
                Tool::Gh => load_gh(&fingerprint, &cwd),
            });
            let mut state = self.lock();
            if state.loaded.len() >= MAX_CACHED {
                state.loaded.clear();
            }
            state.loaded.insert(
                key,
                Loaded {
                    aliases: Arc::clone(&aliases),
                    at: Instant::now(),
                    fingerprint,
                },
            );
            aliases
        });
        self.lock().checked.insert(
            (tool, cwd),
            Checked {
                aliases,
                at: Some(Instant::now()),
                refreshing: false,
            },
        );
    }
}

/// `tool`'s project root for `cwd`, and the config files to watch, the one
/// that wins first.
fn config_files(tool: Tool, cwd: &Path, user: &UserConfig) -> (PathBuf, Vec<PathBuf>) {
    match tool {
        Tool::Git => {
            let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
            let mut files: Vec<PathBuf> = root
                .map(|root| match git_common_dir(&root.join(".git")) {
                    Ok(dir) => dir.join("config"),
                    Err(unreadable) => unreadable,
                })
                .into_iter()
                .collect();
            files.extend(user.git.iter().cloned());
            (root.unwrap_or(cwd).to_path_buf(), files)
        }
        Tool::Cargo => {
            let dirs = cwd.ancestors().map(|dir| dir.join(".cargo"));
            let files = dirs
                .chain(user.cargo_home.clone())
                // Cargo prefers the name without the extension.
                .flat_map(|dir| [dir.join("config"), dir.join("config.toml")])
                .collect();
            (cwd.to_path_buf(), files)
        }
        Tool::Gh => (PathBuf::new(), user.gh.iter().cloned().collect()),
    }
}

/// Open a config file for reading, if it is a regular file of a sane size.
/// Without O_NONBLOCK, opening a FIFO would wait for a writer.
fn open_config(path: &Path) -> io::Result<std::fs::File> {
    let check = |metadata: std::fs::Metadata| {
        if metadata.is_file() && metadata.len() <= MAX_BYTES {
            Ok(())
        } else {
            Err(io::Error::other("not a regular file, or too large"))
        }
    };
    // Before opening too, since that alone can have an effect on a device.
    check(std::fs::metadata(path)?)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    check(file.metadata()?)?;
    Ok(file)
}

fn read_config(path: &Path) -> io::Result<String> {
    let bytes = read_limited(open_config(path)?)?;
    String::from_utf8(bytes).map_err(io::Error::other)
}

/// Read to the end, or fail after [`MAX_BYTES`].
fn read_limited(source: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    source.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("too large"));
    }
    Ok(bytes)
}

/// Follow a worktree's or submodule's `.git` file to the directory that holds
/// the shared config. Fails with the path that can't be read.
fn git_common_dir(dot_git: &Path) -> Result<PathBuf, PathBuf> {
    if dot_git.is_dir() {
        return Ok(dot_git.to_path_buf());
    }
    let link = read_config(dot_git).map_err(|_| dot_git)?;
    let target = link.strip_prefix("gitdir:").ok_or(dot_git)?;
    let git_dir = dot_git.parent().ok_or(dot_git)?.join(target.trim());
    let common = git_dir.join("commondir");
    match read_config(&common) {
        Ok(dir) => Ok(git_dir.join(dir.trim())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(git_dir),
        Err(_) => Err(common),
    }
}

/// Git reads the files itself and follows `include.path`, up to its own limit
/// on depth. What the check here can't cover, [`output`] cuts short.
fn load_git(cwd: &Path, files: &Fingerprint, user: &UserConfig) -> Vec<ToolAlias> {
    let unsafe_to_read = files.iter().any(|(file, _)| {
        !user.git.contains(file)
            && open_config(file).is_err_and(|e| e.kind() != io::ErrorKind::NotFound)
    });
    if unsafe_to_read {
        return Vec::new();
    }
    let mut command = Command::new("git");
    command.args(["config", "-z", "--get-regexp", r"^alias\."]);
    parse_git(&output(command, cwd).unwrap_or_default())
}

/// Entries are `alias.<name>\n<value>\0`; a later one overrides.
fn parse_git(text: &str) -> Vec<ToolAlias> {
    let mut aliases = Vec::new();
    for entry in text.split('\0') {
        let Some((key, value)) = entry.split_once('\n') else {
            continue;
        };
        let name = key.strip_prefix("alias.").unwrap_or_default();
        if let Some(alias) = ToolAlias::from_line(name, value) {
            aliases.retain(|a: &ToolAlias| a.name != alias.name);
            aliases.push(alias);
        }
    }
    aliases
}

fn load_cargo(files: &Fingerprint) -> Vec<ToolAlias> {
    let mut aliases: Vec<ToolAlias> = Vec::new();
    for (file, _) in files.iter().filter(|(_, stamp)| stamp.is_some()) {
        let text = match read_config(file) {
            Ok(text) => text,
            Err(e) => {
                tracing::debug!("skipping {}: {e}", file.display());
                continue;
            }
        };
        for alias in parse_cargo(&text) {
            // The nearest file wins.
            if !aliases.iter().any(|a| a.name == alias.name) {
                aliases.push(alias);
            }
        }
    }
    aliases
}

fn parse_cargo(text: &str) -> Vec<ToolAlias> {
    let config: toml::Table = match text.parse() {
        Ok(config) => config,
        Err(e) => {
            tracing::debug!("can't parse cargo config: {e}");
            return Vec::new();
        }
    };
    let Some(table) = config.get("alias").and_then(|a| a.as_table()) else {
        return Vec::new();
    };
    table
        .iter()
        .filter_map(|(name, value)| {
            // Cargo splits a string at whitespace, without quoting.
            let words: Vec<String> = match value {
                toml::Value::String(line) => line.split_whitespace().map(String::from).collect(),
                toml::Value::Array(words) => words
                    .iter()
                    .map(|word| word.as_str().map(String::from))
                    .collect::<Option<_>>()?,
                _ => return None,
            };
            ToolAlias::new(name, &words.join(" "), Some(words))
        })
        .collect()
}

fn load_gh(config: &Fingerprint, cwd: &Path) -> Vec<ToolAlias> {
    // Without a config file there are none, and gh may not be set up.
    if config.iter().all(|(_, stamp)| stamp.is_none()) {
        return Vec::new();
    }
    let mut command = Command::new("gh");
    command
        .args(["alias", "list"])
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_PROMPT_DISABLED", "1");
    parse_gh(&output(command, cwd).unwrap_or_default())
}

/// `gh alias list` prints a YAML map, one `name: definition` per line. A
/// definition that spans lines is listed by name only.
fn parse_gh(text: &str) -> Vec<ToolAlias> {
    text.lines()
        .filter(|line| !line.starts_with(char::is_whitespace))
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            let value = value.trim();
            if value.starts_with(['|', '>']) {
                return ToolAlias::new(name, "shell script", None);
            }
            let unquoted = [('\'', "''", "'"), ('"', "\\\"", "\"")]
                .into_iter()
                .find_map(|(quote, escaped, plain)| {
                    let inner = value.strip_prefix(quote)?.strip_suffix(quote)?;
                    Some(inner.replace(escaped, plain))
                });
            ToolAlias::from_line(name, unquoted.as_deref().unwrap_or(value))
        })
        .collect()
}

/// `command`'s output, or `None` if it fails, takes too long or prints too
/// much.
fn output(mut command: Command, cwd: &Path) -> Option<String> {
    let mut child = command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .inspect_err(|e| tracing::debug!("can't list aliases: {e}"))
        .ok()?;
    // Read on the side: a full pipe would keep the child from exiting.
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || read_limited(stdout).ok());
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let bytes = reader.join().ok()??;
    status
        .success()
        .then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// The args of `ctx` with the alias in subcommand position expanded, or
/// `None` if there is none. As in the tools, a real subcommand wins.
pub(crate) fn expand(
    ctx: &CommandContext,
    spec: &CompletionSpec,
    aliases: &[ToolAlias],
) -> Option<Vec<String>> {
    let mut args = ctx.args.clone();
    let mut seen = HashSet::new();
    for _ in 0..MAX_ALIAS_HOPS {
        let Some(at) = specs::first_word_index(spec, &args) else {
            break;
        };
        if specs::has_subcommand(spec, &args[at]) {
            break;
        }
        let Some((alias, words)) = aliases
            .iter()
            // Git ignores the case of alias names.
            .find(|a| a.name.eq_ignore_ascii_case(&args[at]))
            .and_then(|a| Some((a, a.words.as_ref()?)))
        else {
            break;
        };
        if !seen.insert(alias.name.as_str()) {
            break;
        }
        args.splice(at..=at, words.iter().cloned());
    }
    (!seen.is_empty()).then_some(args)
}

/// The aliases to list where `spec`'s subcommands are.
pub(crate) fn suggestions<'a>(
    spec: &'a CompletionSpec,
    aliases: &'a [ToolAlias],
) -> impl Iterator<Item = Suggestion> + 'a {
    aliases
        .iter()
        .filter(|a| !specs::has_subcommand(spec, &a.name))
        .map(ToolAlias::suggestion)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(alias: &ToolAlias) -> Option<Vec<&str>> {
        alias
            .words
            .as_ref()
            .map(|w| w.iter().map(String::as_str).collect())
    }

    fn user(dir: &Path) -> UserConfig {
        UserConfig {
            git: vec![dir.join("gitconfig")],
            cargo_home: Some(dir.join("cargo-home")),
            gh: None,
        }
    }

    fn write(path: PathBuf, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn git_output_is_parsed() {
        let aliases = parse_git(
            "alias.co\ncheckout\0alias.lg\nlog --format='%h %s'\0alias.x\n!rm -rf /\n:\0\
             alias.co\nswitch\0alias.a.b\nlog\0alias.bad\nlog 'open\0alias.novalue\0",
        );
        let got: Vec<_> = aliases
            .iter()
            .map(|a| (a.name.as_str(), words(a)))
            .collect();
        assert_eq!(
            got,
            [
                ("lg", Some(vec!["log", "--format=%h %s"])),
                ("x", None),
                ("co", Some(vec!["switch"])),
                ("bad", None),
            ]
        );
        assert_eq!(
            aliases[1].suggestion().description.as_deref(),
            Some("alias → !rm -rf / :")
        );
    }

    #[test]
    fn cargo_config_is_parsed() {
        let aliases = parse_cargo(
            "[alias]\nxt = \"run --package xtask --\"\nl = [\"clippy\", \"a b\"]\n\"a;b\" = \"x\"\nn = 1\n",
        );
        let mut got: Vec<_> = aliases
            .iter()
            .map(|a| (a.name.as_str(), words(a)))
            .collect();
        got.sort();
        assert_eq!(
            got,
            [
                ("l", Some(vec!["clippy", "a b"])),
                ("xt", Some(vec!["run", "--package", "xtask", "--"])),
            ]
        );
        assert!(parse_cargo("[alias").is_empty());
    }

    #[test]
    fn gh_output_is_parsed() {
        let aliases = parse_gh(
            "co: pr checkout\nigrep: '!gh issue list | grep \"it''s\"'\nmine: issue list --author=$1\nlong: |-\n    !a\n    b: c\n",
        );
        let got: Vec<_> = aliases
            .iter()
            .map(|a| (a.name.as_str(), words(a)))
            .collect();
        assert_eq!(
            got,
            [
                ("co", Some(vec!["pr", "checkout"])),
                ("igrep", None),
                ("mine", None),
                ("long", None),
            ]
        );
        assert_eq!(aliases[1].definition, "!gh issue list | grep \"it's\"");
    }

    #[test]
    fn the_nearest_cargo_config_wins() {
        let dir = tempfile::TempDir::new().unwrap();
        let project = dir.path().join("a/b");
        write(project.join(".cargo/config.toml"), "alias.x = 'near'");
        write(
            dir.path().join("a/.cargo/config.toml"),
            "alias.x = 'far'\nalias.y = 'far'",
        );
        write(
            dir.path().join("cargo-home/config.toml"),
            "alias.y = 'home'\nalias.z = 'home'",
        );
        let store = ToolAliases::new(user(dir.path()));
        store.refresh(Tool::Cargo, project.clone());
        let aliases = store.get(Tool::Cargo, &project);
        let mut got: Vec<_> = aliases
            .iter()
            .map(|a| (a.name.as_str(), a.definition.as_str()))
            .collect();
        got.sort();
        assert_eq!(got, [("x", "near"), ("y", "far"), ("z", "home")]);
    }

    #[test]
    fn a_changed_config_is_read_again() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = dir.path().join(".cargo/config.toml");
        let store = ToolAliases::new(user(dir.path()));
        let names = |store: &ToolAliases| -> Vec<String> {
            store.refresh(Tool::Cargo, dir.path().to_path_buf());
            let aliases = store.get(Tool::Cargo, dir.path());
            aliases.iter().map(|a| a.name.clone()).collect()
        };
        assert!(names(&store).is_empty());
        write(config.clone(), "alias.x = 'run'");
        assert_eq!(names(&store), ["x"]);
        write(config, "alias.longer = 'run'");
        assert_eq!(names(&store), ["longer"]);
    }

    #[test]
    fn a_lookup_returns_at_once_and_fills_in_later() {
        let dir = tempfile::TempDir::new().unwrap();
        write(dir.path().join(".cargo/config.toml"), "alias.x = 'run'");
        let store = ToolAliases::new(user(dir.path()));
        assert!(store.get(Tool::Cargo, dir.path()).is_empty());
        let deadline = Instant::now() + Duration::from_secs(10);
        while store.get(Tool::Cargo, dir.path()).is_empty() {
            assert!(Instant::now() < deadline, "aliases never arrived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn mkfifo(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let status = Command::new("mkfifo").arg(path).status().unwrap();
        assert!(status.success());
    }

    /// The aliases a refresh finds, which must not take long: opening a FIFO
    /// nobody writes to blocks forever.
    fn refresh_quickly(tool: Tool, cwd: &Path) -> Vec<String> {
        // The user's config is outside the (hostile) project.
        let home = tempfile::TempDir::new().unwrap();
        let store = ToolAliases::new(user(home.path()));
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn({
            let (store, cwd) = (store.clone(), cwd.to_path_buf());
            move || {
                store.refresh(tool, cwd);
                let _ = done.send(());
            }
        });
        finished
            .recv_timeout(COMMAND_TIMEOUT / 2)
            .expect("refresh blocked");
        let aliases = store.get(tool, cwd);
        aliases.iter().map(|a| a.name.clone()).collect()
    }

    #[test]
    fn a_fifo_in_the_project_does_not_block() {
        for (tool, file) in [
            (Tool::Git, ".git/config"),
            (Tool::Git, ".git"),
            (Tool::Cargo, ".cargo/config"),
            (Tool::Cargo, ".cargo/config.toml"),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            mkfifo(&dir.path().join(file));
            refresh_quickly(tool, dir.path());
        }
        // Of a worktree.
        let dir = tempfile::TempDir::new().unwrap();
        write(dir.path().join(".git"), "gitdir: admin\n");
        mkfifo(&dir.path().join("admin/commondir"));
        refresh_quickly(Tool::Git, dir.path());
    }

    #[test]
    fn an_oversized_config_is_not_read() {
        let huge = |alias: &str| format!("{alias}\n{}", "#\n".repeat(1 << 20));
        let dir = tempfile::TempDir::new().unwrap();
        let config = dir.path().join(".cargo/config.toml");
        write(config.clone(), "alias.gcxbig = 'run'\n");
        assert_eq!(refresh_quickly(Tool::Cargo, dir.path()), ["gcxbig"]);
        write(config, &huge("alias.gcxbig = 'run'"));
        assert!(refresh_quickly(Tool::Cargo, dir.path()).is_empty());

        let status = Command::new("git")
            .args(["init", "-q"])
            .arg(dir.path())
            .status();
        assert!(status.unwrap().success());
        let config = dir.path().join(".git/config");
        let alias = "[alias]\ngcxbig = log";
        let has_alias = |cwd| refresh_quickly(Tool::Git, cwd).contains(&"gcxbig".to_string());
        write(config.clone(), alias);
        assert!(has_alias(dir.path()));
        write(config, &huge(alias));
        assert!(!has_alias(dir.path()));
    }

    /// Git follows `include.path` itself, so all we can do is limit it.
    #[test]
    fn an_include_loop_or_fifo_ends() {
        let dir = tempfile::TempDir::new().unwrap();
        let status = Command::new("git")
            .args(["init", "-q"])
            .arg(dir.path())
            .status();
        assert!(status.unwrap().success());
        let config = dir.path().join(".git/config");
        write(
            config.clone(),
            "[include]\npath = config\n[alias]\ngcxi = log",
        );
        refresh_quickly(Tool::Git, dir.path());

        mkfifo(&dir.path().join(".git/fifo"));
        write(config, "[include]\npath = fifo\n");
        let start = Instant::now();
        let store = ToolAliases::new(user(dir.path()));
        store.refresh(Tool::Git, dir.path().to_path_buf());
        assert!(start.elapsed() < COMMAND_TIMEOUT * 3);
        assert!(store.lock().loaded.len() == 1, "the outcome is cached");
    }

    #[test]
    fn a_worktree_watches_the_main_repository() {
        let dir = tempfile::TempDir::new().unwrap();
        let main = dir.path().join("main/.git");
        write(main.join("config"), "");
        write(main.join("worktrees/w/commondir"), "../..\n");
        let link = format!("gitdir: {}\n", main.join("worktrees/w").display());
        write(dir.path().join("w/.git"), &link);
        let (root, files) = config_files(Tool::Git, &dir.path().join("w/src"), &user(dir.path()));
        assert_eq!(root, dir.path().join("w"));
        assert_eq!(
            files[0].canonicalize().unwrap(),
            main.join("config").canonicalize().unwrap()
        );
    }
}
