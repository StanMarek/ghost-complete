//! Ranking learned from the commands the user ran (`command_log.rs`).
//!
//! Everything is derived from that log: read once in the background, then
//! kept up to date with this session's own commands. Words are counted where
//! they were used, so `feature-x` in `git checkout feature-x` counts for
//! `git checkout` only.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use gc_buffer::{is_assignment, tokenize, Token};
use gc_config::RankingConfig;

use crate::alias::AliasStore;
use crate::command_log::{CommandLog, CommandRecord};
use crate::frecency::{now_secs, FrecencyEntry};
use crate::specs::{self, CompletionSpec};
use crate::types::{Suggestion, SuggestionKind};

/// Distinct uses kept per command, which bounds the work per keystroke.
const MAX_USES: usize = 1000;
/// So many failed runs in a row push a history line down.
const FAILURES_TO_DEMOTE: u8 = 2;
/// Commands that run the rest of the line, without a flag of their own.
const PREFIXES: &[&str] = &["sudo", "time", "nohup", "command", "exec", "noglob"];
/// What a project is built with.
const MARKERS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "go.mod",
    "Makefile",
    "pyproject.toml",
];

type RootId = u32;
/// A command and its first argument, if that could be a subcommand.
type Head = (String, Option<String>);

/// Where the word to complete is.
pub(crate) enum Position<'a> {
    Command,
    /// An argument of `command`, after its (sub)subcommands `path`.
    Argument {
        command: &'a str,
        path: Vec<&'a str>,
        spec: Option<&'a CompletionSpec>,
    },
}

/// What is added to a suggestion's match score, by reason.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Bonus {
    pub directory: u32,
    pub project: u32,
    pub global: u32,
    pub sequence: u32,
}

impl Bonus {
    pub fn total(self) -> u32 {
        self.directory
            .saturating_add(self.project)
            .saturating_add(self.global)
            .saturating_add(self.sequence)
    }
}

/// Decayed uses.
#[derive(Clone, Copy, Default)]
struct Uses {
    here: f64,
    /// In other projects of the same type.
    similar: f64,
    anywhere: f64,
}

#[derive(Default)]
struct Line {
    uses: Vec<(RootId, FrecencyEntry)>,
    failures_in_a_row: u8,
    succeeded: bool,
}

/// The scores for one position, kept while the user types a word there.
struct Words {
    position: (Option<(String, Vec<String>)>, PathBuf),
    uses: HashMap<String, Uses>,
    sequence: HashMap<String, f64>,
    /// How often each command followed the previous one, by command word.
    following: HashMap<String, Vec<(Option<String>, f64)>>,
}

#[derive(Default)]
struct Model {
    roots: HashMap<PathBuf, RootId>,
    /// Bits of [`MARKERS`], by [`RootId`].
    project_types: Vec<u8>,
    /// Arguments by command word.
    uses: HashMap<String, HashMap<(RootId, Vec<String>), FrecencyEntry>>,
    lines: HashMap<String, Line>,
    /// Lines that never ran because the command doesn't exist.
    not_found: HashSet<String>,
    followers: HashMap<Head, HashMap<(RootId, Head), FrecencyEntry>>,
    /// The last command of each session.
    last: HashMap<u32, Head>,
    /// The command before the one being typed.
    previous: Option<Head>,
    words: Option<Arc<Words>>,
}

pub(crate) struct Learned {
    model: Arc<Mutex<Model>>,
    pub(crate) weights: RankingConfig,
}

fn lock(model: &Mutex<Model>) -> MutexGuard<'_, Model> {
    model.lock().unwrap_or_else(|e| e.into_inner())
}

impl Learned {
    pub(crate) fn empty() -> Self {
        Self {
            model: Arc::default(),
            weights: RankingConfig::default(),
        }
    }

    /// Reads the log in the background. Until then nothing is boosted.
    pub(crate) fn load_async() -> Self {
        let learned = Self::empty();
        let model = Arc::clone(&learned.model);
        std::thread::spawn(move || {
            let mut loaded = Model::load();
            let mut model = lock(&model);
            // Commands of this session so far are in the log too.
            loaded.previous = model.previous.take();
            *model = loaded;
        });
        learned
    }

    /// Reads the log and continues where it ends.
    pub(crate) fn load_now(&self) {
        *lock(&self.model) = Model::load();
    }

    pub(crate) fn learn(&self, record: &CommandRecord) {
        lock(&self.model).add(record);
    }

    pub(crate) fn forget(&self) {
        *lock(&self.model) = Model::default();
    }

    /// Remove history lines whose command was never found.
    pub(crate) fn drop_not_found(&self, history: &mut Vec<Suggestion>) {
        let model = lock(&self.model);
        if !model.not_found.is_empty() {
            history.retain(|s| !model.not_found.contains(&s.text));
        }
    }

    pub(crate) fn scorer(
        &self,
        position: Position<'_>,
        cwd: &Path,
        aliases: &AliasStore,
    ) -> Scorer<'_> {
        let mut model = lock(&self.model);
        let root = model.root_id(cwd);
        let words = model.words_at(&position, cwd, root, aliases);
        Scorer {
            model,
            weights: &self.weights,
            words,
            root,
            now: now_secs(),
        }
    }
}

pub(crate) struct Scorer<'a> {
    model: MutexGuard<'a, Model>,
    weights: &'a RankingConfig,
    words: Arc<Words>,
    root: RootId,
    now: u64,
}

impl Scorer<'_> {
    pub(crate) fn bonus(&self, suggestion: &Suggestion) -> Bonus {
        if suggestion.kind == SuggestionKind::History {
            return self.line_bonus(&suggestion.text);
        }
        let word = normalize(&suggestion.text);
        self.points(
            self.words.uses.get(word).copied().unwrap_or_default(),
            self.words.sequence.get(word).copied().unwrap_or_default(),
        )
    }

    fn line_bonus(&self, line: &str) -> Bonus {
        let mut uses = Uses::default();
        let line_uses = self.model.lines.get(line);
        for (root, entry) in line_uses.iter().flat_map(|line| &line.uses) {
            self.model
                .count(&mut uses, *root, self.root, entry, self.now);
        }
        self.points(uses, self.line_sequence(line))
    }

    fn points(&self, uses: Uses, sequence: f64) -> Bonus {
        // The first uses matter most, and a habit can't drown a much better
        // match.
        let points = |uses: f64, weight: u16| ((1.0 + uses).log2() * f64::from(weight)) as u32;
        Bonus {
            directory: points(uses.here, self.weights.directory),
            project: points(uses.similar, self.weights.project),
            global: points(uses.anywhere, self.weights.global),
            sequence: points(sequence, self.weights.sequence),
        }
    }

    /// Whether a history line keeps failing.
    pub(crate) fn is_failing(&self, suggestion: &Suggestion) -> bool {
        suggestion.kind == SuggestionKind::History && self.is_failing_line(&suggestion.text)
    }

    fn is_failing_line(&self, line: &str) -> bool {
        self.model.lines.get(line).is_some_and(|line| {
            line.failures_in_a_row >= FAILURES_TO_DEMOTE
                || (line.failures_in_a_row > 0 && !line.succeeded)
        })
    }

    /// The command the user most likely means by `typed`: one that was run
    /// before, or is in `history` (latest first), and starts with it.
    pub(crate) fn best_line(&self, typed: &str, history: &[String]) -> Option<String> {
        let recorded = self.model.lines.iter().map(|(line, record)| {
            let last_use = record.uses.iter().map(|(_, entry)| entry.reference_secs);
            (line, last_use.max().unwrap_or(0), 0)
        });
        let history = history.iter().enumerate();
        history
            .map(|(age, line)| (line, 0, age))
            .chain(recorded)
            .filter(|(line, ..)| {
                line.strip_prefix(typed)
                    .is_some_and(|rest| !rest.trim().is_empty())
                    && !line.contains(char::is_control)
                    && !self.model.not_found.contains(*line)
                    && !self.is_failing_line(line)
            })
            .max_by_key(|(line, last_use, age)| {
                (self.line_bonus(line).total(), *last_use, Reverse(*age))
            })
            .map(|(line, ..)| line.clone())
    }

    /// Splits at spaces only: there can be thousands of history lines, and a
    /// quoted word is no subcommand anyway.
    fn line_sequence(&self, line: &str) -> f64 {
        if self.words.following.is_empty() {
            return 0.0;
        }
        let mut words = line.split_ascii_whitespace();
        let command = words.find(|word| !PREFIXES.contains(word) && !is_assignment(word));
        let Some(following) = command.and_then(|command| self.words.following.get(command)) else {
            return 0.0;
        };
        let argument = subcommand(words);
        following
            .iter()
            .find(|(next, _)| next.as_deref() == argument)
            .map_or(0.0, |(_, runs)| *runs)
    }
}

/// How often something followed: here if it ever did, else anywhere.
fn followed<'a>(
    runs: impl Iterator<Item = (&'a (RootId, Head), &'a FrecencyEntry)>,
    root: RootId,
    now: u64,
) -> f64 {
    let (mut here, mut anywhere) = (0.0, 0.0);
    for ((at, _), entry) in runs {
        let score = entry.actual_score(now);
        anywhere += score;
        if *at == root {
            here += score;
        }
    }
    if here > 0.0 {
        here
    } else {
        anywhere
    }
}

impl Model {
    fn load() -> Self {
        let mut model = Self::default();
        for record in CommandLog::open_default().iter().flat_map(CommandLog::load) {
            model.add(&record);
        }
        model
    }

    fn add(&mut self, record: &CommandRecord) {
        self.words = None;
        let root = self.root_id(Path::new(&record.dir));
        // 126 and 127: the shell couldn't run it.
        let ran = !matches!(record.status, 126 | 127);
        // Above 128 a signal ended it, which is how one leaves a dev server.
        let failed = (1..=128).contains(&record.status);

        let line = self.lines.entry(record.line.clone()).or_default();
        line.succeeded |= !failed;
        line.failures_in_a_row = if failed {
            line.failures_in_a_row.saturating_add(1)
        } else {
            0
        };
        if ran {
            self.not_found.remove(&record.line);
        } else {
            if !line.succeeded && line.uses.is_empty() {
                self.not_found.insert(record.line.clone());
            }
            return;
        }
        match line.uses.iter_mut().find(|(at, _)| *at == root) {
            Some((_, entry)) => entry.record_at(record.at),
            None => line.uses.push((root, FrecencyEntry::first_at(record.at))),
        }

        for (command, args) in segments(&record.line) {
            let head = head(&command, &args);
            if let Some(before) = self.last.insert(record.session, head.clone()) {
                self.followers
                    .entry(before)
                    .or_default()
                    .entry((root, head.clone()))
                    .and_modify(|entry| entry.record_at(record.at))
                    .or_insert_with(|| FrecencyEntry::first_at(record.at));
            }
            self.previous = Some(head);

            let uses = self.uses.entry(command).or_default();
            uses.entry((root, args))
                .and_modify(|entry| entry.record_at(record.at))
                .or_insert_with(|| FrecencyEntry::first_at(record.at));
            if uses.len() > MAX_USES + MAX_USES / 8 {
                keep_best(uses, record.at);
            }
        }
    }

    /// The repository `dir` is in, or `dir` itself.
    fn root_id(&mut self, dir: &Path) -> RootId {
        // By directory first: finding the repository reads the disk.
        if let Some(id) = self.roots.get(dir) {
            return *id;
        }
        let root = dir
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .unwrap_or(dir);
        let id = match self.roots.get(root) {
            Some(id) => *id,
            None => {
                let id = self.project_types.len() as RootId;
                let types = MARKERS.iter().enumerate();
                self.project_types.push(
                    types
                        .filter(|(_, marker)| root.join(marker).exists())
                        .fold(0, |types, (bit, _)| types | 1 << bit),
                );
                self.roots.insert(root.to_owned(), id);
                id
            }
        };
        self.roots.insert(dir.to_owned(), id);
        id
    }

    fn count(&self, uses: &mut Uses, at: RootId, here: RootId, entry: &FrecencyEntry, now: u64) {
        let score = entry.actual_score(now);
        uses.anywhere += score;
        if at == here {
            uses.here += score;
        } else if self.project_types[at as usize] & self.project_types[here as usize] != 0 {
            uses.similar += score;
        }
    }

    fn words_at(
        &mut self,
        position: &Position<'_>,
        cwd: &Path,
        root: RootId,
        aliases: &AliasStore,
    ) -> Arc<Words> {
        let key = match position {
            Position::Command => None,
            Position::Argument { command, path, .. } => Some((
                (*command).to_owned(),
                path.iter().map(|s| (*s).to_owned()).collect(),
            )),
        };
        let key = (key, cwd.to_owned());
        if let Some(words) = self.words.as_ref().filter(|words| words.position == key) {
            return Arc::clone(words);
        }
        let mut words = Words {
            position: key,
            uses: HashMap::new(),
            sequence: HashMap::new(),
            following: HashMap::new(),
        };
        let now = now_secs();
        let followers = (self.previous.as_ref()).and_then(|head| self.followers.get(head));
        let mut by_head: HashMap<&Head, Vec<_>> = HashMap::new();
        for run in followers.into_iter().flatten() {
            by_head.entry(&run.0 .1).or_default().push(run);
        }
        for ((command, argument), runs) in by_head {
            let runs = followed(runs.into_iter(), root, now);
            let following = words.following.entry(command.clone()).or_default();
            following.push((argument.clone(), runs));
        }
        let mut following: HashMap<String, Vec<_>> = HashMap::new();
        match position {
            Position::Command => {
                for (command, uses) in &self.uses {
                    let word = words.uses.entry(command.clone()).or_default();
                    for ((at, _), entry) in uses {
                        self.count(word, *at, root, entry, now);
                    }
                }
                for run in followers.into_iter().flatten() {
                    let ((_, (command, _)), _) = run;
                    following.entry(command.clone()).or_default().push(run);
                }
            }
            Position::Argument {
                command,
                path,
                spec,
            } => {
                // `g push` counts for `git` when `g` is an alias of it.
                let expand = |typed: &str| -> Option<Vec<String>> {
                    if typed == *command {
                        return Some(Vec::new());
                    }
                    let mut expanded = aliases.get(typed)?;
                    (expanded.first()? == command).then(|| expanded.split_off(1))
                };
                for (typed, uses) in &self.uses {
                    let Some(prefix) = expand(typed) else {
                        continue;
                    };
                    for ((at, args), entry) in uses {
                        let args: Vec<String> = prefix.iter().chain(args).cloned().collect();
                        for word in words_after(*spec, &args, path) {
                            let word = words.uses.entry(word.to_owned()).or_default();
                            self.count(word, *at, root, entry, now);
                        }
                    }
                }
                for run in followers.into_iter().flatten().filter(|_| path.is_empty()) {
                    let ((_, (typed, argument)), _) = run;
                    let word = expand(typed)
                        .and_then(|prefix| prefix.into_iter().next().or_else(|| argument.clone()));
                    if let Some(word) = word {
                        following.entry(word).or_default().push(run);
                    }
                }
            }
        }
        words.sequence = following
            .into_iter()
            .map(|(word, runs)| (word, followed(runs.into_iter(), root, now)))
            .collect();
        let words = Arc::new(words);
        self.words = Some(Arc::clone(&words));
        words
    }
}

/// The words of a command with `args` that were typed right after the
/// subcommands `path`.
fn words_after<'a>(
    spec: Option<&'a CompletionSpec>,
    args: &'a [String],
    path: &[&str],
) -> Vec<&'a str> {
    let subcommands = spec.map_or_else(Vec::new, |spec| specs::subcommand_words(spec, args));
    let walked = subcommands.iter().map(|(_, name)| *name);
    if !walked.take(path.len()).eq(path.iter().copied()) {
        return Vec::new();
    }
    let start = match path.len() {
        0 => 0,
        n => subcommands[n - 1].0 + 1,
    };
    // The next subcommand belongs here too, by its canonical name.
    let next = subcommands.get(path.len());
    let end = next.map_or(args.len(), |(at, _)| *at);
    args[start..end]
        .iter()
        .flat_map(|word| match gc_buffer::attached_value_start(word) {
            Some(value) => [normalize(&word[..value]), normalize(&word[value..])],
            None => [normalize(word), ""],
        })
        .filter(|word| !word.is_empty())
        .chain(next.map(|(_, name)| *name))
        .collect()
}

/// Directories are offered as `src/` and flags as `--color=`, but typed
/// without the end as often.
fn normalize(word: &str) -> &str {
    word.trim_end_matches(['/', '='])
}

fn head(command: &str, args: &[String]) -> Head {
    let argument = subcommand(args.iter().map(String::as_str));
    (command.to_owned(), argument.map(str::to_owned))
}

/// The first of `args` that is no flag, if it could be a subcommand.
fn subcommand<'a>(mut args: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    args.find(|arg| !arg.starts_with('-')).filter(|arg| {
        arg.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b":-_".contains(&b))
    })
}

/// The commands of a line with their arguments, without redirections,
/// assignments and the likes of `sudo`.
fn segments(line: &str) -> Vec<(String, Vec<String>)> {
    let mut segments = vec![Vec::new()];
    let mut is_target = false;
    for token in tokenize(line).tokens {
        match token {
            Token::Word(word) => {
                if !std::mem::take(&mut is_target) {
                    segments.last_mut().expect("never empty").push(word);
                }
            }
            Token::RedirectOut
            | Token::RedirectAppend
            | Token::RedirectIn
            | Token::Heredoc
            | Token::HereString => is_target = true,
            Token::Pipe | Token::And | Token::Or | Token::Semicolon | Token::Background => {
                is_target = false;
                segments.push(Vec::new());
            }
        }
    }
    segments
        .into_iter()
        .filter_map(|mut words| {
            let start = (0..words.len()).find(|&i| {
                let runs_the_rest = PREFIXES.contains(&words[i].as_str())
                    && words.get(i + 1).is_some_and(|next| !next.starts_with('-'));
                !runs_the_rest && !is_assignment(&words[i])
            })?;
            let args = words.split_off(start + 1);
            Some((words.pop()?, args))
        })
        .collect()
}

fn keep_best(uses: &mut HashMap<(RootId, Vec<String>), FrecencyEntry>, now: u64) {
    let mut scores: Vec<f64> = uses.values().map(|e| e.actual_score(now)).collect();
    scores.sort_by(|a, b| b.total_cmp(a));
    let least = scores[MAX_USES];
    uses.retain(|_, entry| entry.actual_score(now) >= least);
}
