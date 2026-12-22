//! `ghost-complete spec new`: draft a completion spec from `--help`.

mod help;

use std::collections::HashMap;
use std::future::Future;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use gc_config::GhostConfig;
use gc_suggest::probe;
use gc_suggest::spec_dirs::partition_spec_dirs;
use serde_json::{json, Map, Value as Json};
use tokio::sync::Semaphore;

use crate::sanitize::{sanitize_for_terminal, sanitize_path};
use help::{Entry, Help, Opt, Value};

const TIMEOUT: Duration = Duration::from_secs(5);
const PARALLEL: usize = 8;
/// Programs run in all. `aws` alone would take thousands.
const MAX_RUNS: usize = 500;
/// How many of a kind the summary names.
const MAX_NAMED: usize = 8;

#[derive(clap::Args)]
pub struct Options {
    /// The command, by name or path
    command: String,
    /// How many levels of subcommands to read
    #[arg(long, value_name = "N", default_value_t = 3)]
    depth: usize,
    /// Print the spec instead of writing it
    #[arg(long)]
    dry_run: bool,
    /// Replace an existing spec
    #[arg(long)]
    force: bool,
}

pub fn run(config_path: Option<&Path>, options: &Options) -> Result<()> {
    let path = std::env::var("PATH").unwrap_or_default();
    let program = if options.command.contains('/') {
        std::fs::canonicalize(&options.command)
            .with_context(|| format!("can't find {}", sanitize_for_terminal(&options.command)))?
    } else {
        probe::find_program(&options.command, &path).with_context(|| {
            format!("{} is not in PATH", sanitize_for_terminal(&options.command))
        })?
    };
    let name = options.command.rsplit('/').next().unwrap_or_default();
    if name.is_empty() || name.starts_with(['.', '-']) || name.contains(char::is_control) {
        bail!("{name:?} can't be the name of a spec");
    }

    let config = GhostConfig::load(config_path).context("failed to load config")?;
    let file = spec_file(&config.paths.spec_dirs, name)?;
    // Before the work, and again when writing.
    if !options.dry_run && !options.force && file.exists() {
        bail!(already_exists(&file));
    }

    let reader = Arc::new(Reader {
        name: name.to_string(),
        is_cobra: probe::is_cobra(&program),
        program,
        env: std::env::vars().collect(),
        depth: options.depth,
        running: Semaphore::new(PARALLEL),
        left: Semaphore::new(MAX_RUNS),
    });
    eprintln!("Reading the help of {} …", sanitize_for_terminal(name));
    let draft = tokio::runtime::Runtime::new()?
        .block_on(reader.read(Vec::new(), None))
        .with_context(|| format!("can't read the help of {}", sanitize_for_terminal(name)))?;
    let has_nothing = draft.commands.is_empty() && draft.help.options.is_empty();
    if has_nothing && draft.help.args.is_empty() {
        bail!(
            "found no options and no subcommands in `{} --help`",
            sanitize_for_terminal(name)
        );
    }

    let mut spec = Map::from_iter([("name".to_string(), json!(name))]);
    spec.extend(draft.to_json());
    let text = serde_json::to_string_pretty(&spec)? + "\n";
    let mut parsed = gc_suggest::specs::parse_spec_checked_and_sanitized(&text)
        .context("the drafted spec is not valid")?;
    let warnings = gc_suggest::specs::validate_spec_generators(&mut parsed);

    // The spec alone goes to stdout.
    let mut out = std::io::stderr().lock();
    if options.dry_run {
        std::io::stdout().write_all(text.as_bytes())?;
    } else {
        write_spec(&file, &text, options.force)?;
        writeln!(out, "Wrote {}", sanitize_path(&file))?;
    }
    for warning in warnings {
        writeln!(out, "warning: {}", sanitize_for_terminal(&warning))?;
    }
    draft.summarize(&mut out)?;
    if gc_suggest::embedded::embedded_spec_contents(&format!("{name}.json")).is_some() {
        writeln!(
            out,
            "\nGhost Complete comes with a spec for {0}, which has more than --help tells. This one \
             replaces it.",
            sanitize_for_terminal(name)
        )?;
    }
    if !options.dry_run {
        writeln!(
            out,
            "\nOpen a new terminal to use it. The format is described in docs/COMPLETION_SPEC.md."
        )?;
    }
    Ok(())
}

fn already_exists(file: &Path) -> String {
    format!(
        "{} exists; use --force to replace it or --dry-run to only print the new one",
        sanitize_path(file)
    )
}

/// In the first configured directory, or else the one that is always searched.
fn spec_file(configured: &[String], name: &str) -> Result<PathBuf> {
    let dir = match partition_spec_dirs(configured).valid.into_iter().next() {
        Some(dir) => dir,
        None => gc_config::config_dir()
            .context("can't tell where the config directory is")?
            .join("specs"),
    };
    Ok(dir.join(format!("{name}.json")))
}

fn write_spec(file: &Path, text: &str, force: bool) -> Result<()> {
    let dir = file.parent().context("no directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("can't create {}", sanitize_path(dir)))?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(text.as_bytes())?;
    let written = if force {
        temp.persist(file)
    } else {
        temp.persist_noclobber(file)
    };
    match written {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => bail!(already_exists(file)),
        Err(e) => Err(e.error).with_context(|| format!("can't write {}", sanitize_path(file))),
    }
}

/// A command with what was found out about it.
#[derive(Default)]
struct Draft {
    entry: Entry,
    help: Help,
    commands: Vec<Draft>,
    /// Options whose help doesn't say whether they take a value.
    unclear: Vec<String>,
    /// Its help could not be read, or there were too many commands.
    is_unread: bool,
}

struct Reader {
    name: String,
    program: PathBuf,
    is_cobra: bool,
    env: HashMap<String, String>,
    depth: usize,
    running: Semaphore,
    left: Semaphore,
}

type Reading = Pin<Box<dyn Future<Output = Option<Draft>> + Send>>;

impl Reader {
    /// `args` lead to the command. `parent` is the help above, which programs
    /// print again when they don't know the subcommand. `None` if there is no
    /// help or it is that one.
    fn read(self: &Arc<Self>, args: Vec<String>, parent: Option<Arc<str>>) -> Reading {
        let this = Arc::clone(self);
        Box::pin(async move {
            this.left.try_acquire().ok()?.forget();
            let text = {
                let _running = this.running.acquire().await.ok()?;
                probe::help(&this.program, &args, &this.env, TIMEOUT).await
            };
            let text: Arc<str> = match text {
                Ok(text) => text.into(),
                Err(e) => {
                    tracing::debug!("no help for {args:?}: {e:#}");
                    return None;
                }
            };
            if parent.is_some_and(|parent| parent == text) {
                return None;
            }

            let path: Vec<String> = [this.name.clone()]
                .into_iter()
                .chain(args.clone())
                .collect();
            let mut draft = Draft {
                help: help::parse(&text, &path),
                ..Draft::default()
            };
            let mut entries = std::mem::take(&mut draft.help.commands);
            let known = entries.len();
            if this.is_cobra {
                this.ask_cobra(&args, &mut draft, &mut entries).await;
            }

            let is_deepest = args.len() >= this.depth;
            let mut children = Vec::new();
            for (i, entry) in entries.into_iter().enumerate() {
                let is_listed = i < known;
                if is_deepest {
                    children.extend(is_listed.then_some((entry, is_listed, None)));
                    continue;
                }
                let args = args.iter().chain([&entry.names[0]]).cloned().collect();
                let reading = tokio::spawn(this.read(args, Some(Arc::clone(&text))));
                children.push((entry, is_listed, Some(reading)));
            }
            for (entry, is_listed, reading) in children {
                let is_read = reading.is_some();
                let child = match reading {
                    Some(reading) => reading.await.ok().flatten(),
                    None => None,
                };
                // cobra offers values for arguments the same way. They aren't
                // commands, so they have no help of their own.
                if child.is_none() && !is_listed {
                    continue;
                }
                draft.commands.push(Draft {
                    is_unread: is_read && child.is_none(),
                    entry,
                    ..child.unwrap_or_default()
                });
            }
            // A command that isn't one takes it for an argument.
            if !draft.commands.is_empty() {
                draft.help.args.clear();
            }
            Some(draft)
        })
    }

    /// Adds what the help left out, or shows in a layout that we can't read.
    async fn ask_cobra(&self, args: &[String], draft: &mut Draft, entries: &mut Vec<Entry>) {
        let cwd = std::env::temp_dir();
        for partial in ["", "-"] {
            let run = probe::cobra(&self.program, args, partial, &cwd, &self.env, TIMEOUT);
            for (value, description) in run.await.unwrap_or_default() {
                let description = description.unwrap_or_default();
                if value.starts_with('-') {
                    let name = value.trim_end_matches('=').to_string();
                    let options = &mut draft.help.options;
                    if !options.iter().any(|o| o.names.contains(&name)) {
                        draft.unclear.push(name.clone());
                        options.push(Opt {
                            names: vec![name],
                            description,
                            values: Vec::new(),
                        });
                    }
                } else if partial.is_empty()
                    && value != "help"
                    // The program's own subcommands, not a list of files.
                    && draft.help.args.is_empty()
                    && !value.contains(['/', ' '])
                    && !entries.iter().any(|entry| entry.names.contains(&value))
                {
                    entries.push(Entry {
                        names: vec![value],
                        description,
                    });
                }
            }
        }
    }
}

impl Draft {
    fn to_json(&self) -> Map<String, Json> {
        let mut spec = Map::new();
        if !self.entry.names.is_empty() {
            spec.insert("name".into(), json!(self.entry.names[0]));
        }
        if self.entry.names.len() > 1 {
            spec.insert("aliases".into(), json!(self.entry.names[1..]));
        }
        add_description(&mut spec, &self.entry.description);
        if !self.commands.is_empty() {
            let commands: Vec<_> = self.commands.iter().map(Draft::to_json).collect();
            spec.insert("subcommands".into(), json!(commands));
        }
        if !self.help.options.is_empty() {
            let options: Vec<_> = self.help.options.iter().map(option_json).collect();
            spec.insert("options".into(), json!(options));
        }
        if !self.help.args.is_empty() {
            let args: Vec<_> = self.help.args.iter().map(arg_json).collect();
            spec.insert("args".into(), json!(args));
        }
        spec
    }

    /// Calls `f` with this command and those below, and their full names.
    fn visit<'a>(&'a self, path: &str, f: &mut dyn FnMut(&str, &'a Draft)) {
        f(path, self);
        for command in &self.commands {
            command.visit(format!("{path} {}", command.entry.names[0]).trim(), f);
        }
    }

    fn summarize(&self, out: &mut dyn Write) -> Result<()> {
        let (mut commands, mut options, mut args) = (0, 0, 0);
        let (mut unread, mut unclear, mut open) = (Vec::new(), Vec::new(), Vec::new());
        self.visit("", &mut |path, draft| {
            commands += draft.commands.len();
            options += draft.help.options.len();
            args += draft.help.args.len();
            if draft.is_unread {
                unread.push(path.to_string());
            }
            let full = |name: &str| format!("{path} {name}").trim().to_string();
            unclear.extend(draft.unclear.iter().map(|name| full(name)));
            let is_open = |value: &Value| value.choices.is_empty() && template(value).is_none();
            for option in &draft.help.options {
                if option.values.iter().any(is_open) {
                    open.push(full(option.names.last().expect("has a name")));
                }
            }
            let values = draft.help.args.iter().filter(|value| is_open(value));
            open.extend(values.map(|value| full(&format!("<{}>", value.name))));
        });
        writeln!(
            out,
            "Found {commands} subcommands, {options} options and {args} arguments."
        )?;
        let mut check = |what: &str, names: &[String]| -> Result<()> {
            if names.is_empty() {
                return Ok(());
            }
            writeln!(out, "\n{what} ({}):", names.len())?;
            for name in names.iter().take(MAX_NAMED) {
                writeln!(out, "  {}", sanitize_for_terminal(name))?;
            }
            if names.len() > MAX_NAMED {
                writeln!(out, "  …")?;
            }
            Ok(())
        };
        check("No help could be read for these commands", &unread)?;
        check("Check whether these options take a value", &unclear)?;
        check("The spec has no suggestions for these values", &open)
    }
}

fn add_description(spec: &mut Map<String, Json>, description: &str) {
    if !description.is_empty() {
        spec.insert("description".into(), json!(description));
    }
}

fn option_json(option: &Opt) -> Json {
    let mut spec = Map::from_iter([("name".to_string(), json!(option.names))]);
    add_description(&mut spec, &option.description);
    // Here it means the option, not several values after it.
    let once = |value: &Value| Value {
        is_repeated: false,
        ..value.clone()
    };
    let args: Vec<Json> = option.values.iter().map(|v| arg_json(&once(v))).collect();
    match &args[..] {
        [] => {}
        [arg] => {
            spec.insert("args".into(), arg.clone());
        }
        _ => {
            spec.insert("args".into(), json!(args));
        }
    }
    if option.values.iter().any(|value| value.is_repeated) {
        spec.insert("isRepeatable".into(), json!(true));
    }
    Json::Object(spec)
}

fn arg_json(value: &Value) -> Json {
    let mut spec = Map::from_iter([("name".to_string(), json!(value.name))]);
    if !value.choices.is_empty() {
        spec.insert("suggestions".into(), json!(value.choices));
    } else if let Some(template) = template(value) {
        spec.insert("template".into(), json!(template));
    }
    if value.is_optional {
        spec.insert("isOptional".into(), json!(true));
    }
    if value.is_repeated {
        spec.insert("isVariadic".into(), json!(true));
    }
    Json::Object(spec)
}

/// Files or directories, or neither, going by the name of the value.
fn template(value: &Value) -> Option<&'static str> {
    let mut words = value.name.split(|c: char| !c.is_alphanumeric());
    let is = |names: &[&str], word: &str| names.contains(&word);
    if words
        .clone()
        .any(|w| is(&["dir", "directory", "folder", "dirname"], w))
    {
        return Some("folders");
    }
    words
        .any(|w| {
            is(
                &["file", "files", "filename", "path", "paths", "pathname"],
                w,
            )
        })
        .then_some("filepaths")
}
