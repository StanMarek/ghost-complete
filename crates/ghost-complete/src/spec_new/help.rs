//! Reads what `--help` prints: clap, cobra, argparse and GNU layouts.
//!
//! They agree on more than it seems. An option starts a line, two spaces or a
//! new line separate it from its description, and commands are listed under a
//! heading that says so.

use std::sync::LazyLock;

use regex::Regex;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Help {
    pub commands: Vec<Entry>,
    pub options: Vec<Opt>,
    pub args: Vec<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    /// The name, then its aliases.
    pub names: Vec<String>,
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Opt {
    pub names: Vec<String>,
    pub description: String,
    pub values: Vec<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Value {
    pub name: String,
    pub choices: Vec<String>,
    pub is_optional: bool,
    pub is_repeated: bool,
}

macro_rules! regex {
    ($pattern:expr) => {{
        static REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());
        &*REGEX
    }};
}

/// `path` is how the command was called, `["docker", "run"]`.
pub fn parse(text: &str, path: &[String]) -> Help {
    let text = plain(text);
    let lines: Vec<&str> = text.lines().collect();
    let mut help = Help {
        options: options(&lines),
        commands: commands(&lines),
        ..Help::default()
    };
    if help.commands.is_empty() {
        help.args = positionals(&lines, path);
    }
    if help.options.is_empty() {
        help.options = usage_options(&lines);
    }
    help
}

/// Without colors, overstrikes (`N\x08NA\x08A`) and tabs.
fn plain(text: &str) -> String {
    let text = regex!(r"\x1b\[[0-9;:?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|.\x08")
        .replace_all(text, "");
    text.replace('\t', "        ")
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Splits at the first run of two spaces: what it is, and its description
/// with the column where that starts.
fn columns(line: &str) -> (&str, Option<(usize, &str)>) {
    let start = indent(line);
    let body = &line[start..];
    match body.find("  ") {
        Some(at) => {
            let rest = body[at..].trim_start();
            let column = line.len() - rest.len();
            (&body[..at], (!rest.is_empty()).then_some((column, rest)))
        }
        None => (body.trim_end(), None),
    }
}

/// The lines from `lines[1]` on that go on with the description of
/// `lines[0]`, up to the first blank one.
fn description(lines: &[&str]) -> String {
    let start = indent(lines[0]);
    let first = columns(lines[0]).1;
    let mut words: Vec<&str> = first
        .iter()
        .flat_map(|(_, t)| t.split_whitespace())
        .collect();
    for line in &lines[1..] {
        let belongs = match first {
            Some((column, _)) => indent(line) + 1 >= column,
            None => indent(line) > start && !is_option(line),
        };
        if line.trim().is_empty() || !belongs {
            break;
        }
        words.extend(line.split_whitespace());
    }
    words.join(" ")
}

fn is_option(line: &str) -> bool {
    regex!(r"^\s*--?[A-Za-z0-9?@#]").is_match(line)
}

// --- Options ----------------------------------------------------------------

fn options(lines: &[&str]) -> Vec<Opt> {
    let mut found: Vec<Opt> = Vec::new();
    // Where descriptions start. An option can't.
    let mut column = usize::MAX;
    for (i, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if !is_option(line) || indent(line) >= column {
            if indent(line) == 0 {
                column = usize::MAX;
            }
            continue;
        }
        let (left, right) = columns(line);
        let Some((names, mut values)) = option(left) else {
            continue;
        };
        column = match right {
            Some((column, _)) => column,
            // The description starts on the next line.
            None => lines
                .get(i + 1)
                .filter(|next| indent(next) > indent(line) && !is_option(next))
                .map_or(usize::MAX, |next| indent(next)),
        };
        let description = description(&lines[i..]);
        // Choices that clap's long help lists after a blank line.
        let rest = lines[i + 1..]
            .iter()
            .take_while(|l| l.trim().is_empty() || indent(l) > indent(line) && !is_option(l));
        let mut choices = choices(&description);
        if choices.is_empty() {
            choices = listed_choices(rest.copied());
        }
        if let [value] = &mut values[..] {
            if value.choices.is_empty() {
                value.choices = choices;
            }
        }
        // `--help` is often repeated for every group of options.
        if !found
            .iter()
            .any(|o| o.names.iter().any(|n| names.contains(n)))
        {
            found.push(Opt {
                names,
                description,
                values,
            });
        }
    }
    found
}

/// `[--pid <pid>]` and `[-h|--help]` in the usage line, for programs that
/// don't describe their options.
fn usage_options(lines: &[&str]) -> Vec<Opt> {
    let usage = usage(lines).unwrap_or_default();
    groups(&usage)
        .iter()
        .filter_map(|group| option(group.strip_prefix('[')?.strip_suffix(']')?))
        .map(|(names, values)| Opt {
            names,
            values,
            ..Opt::default()
        })
        .collect()
}

/// `-o, --output <FILE>`, `-b ADDRESS, --bind ADDRESS`, `--color[=WHEN]`,
/// `--arg NAME VALUE`.
fn option(text: &str) -> Option<(Vec<String>, Vec<Value>)> {
    let name = regex!(r"^--?[A-Za-z0-9?@#][A-Za-z0-9_.?-]*");
    let mut names = Vec::new();
    let mut values = Vec::new();
    let mut rest = text;
    while let Some(found) = name.find(rest) {
        names.push(found.as_str().trim_end_matches('.').to_string());
        rest = &rest[found.end()..];
        // Up to the next name. A space alone is not enough after a long one:
        // Go shows the word in backquotes in a description as the value, and
        // for some that is another flag.
        let next = if found.as_str().starts_with("--") {
            regex!(r"(?:,\s*|\s*[|/]\s*)--?[A-Za-z0-9?@#]")
        } else {
            regex!(r"(?:,\s*|\s+|\s*[|/]\s*)--?[A-Za-z0-9?@#]")
        };
        let end = next.find(rest).map_or(rest.len(), |next| next.start());
        let own = groups(rest[..end].trim().trim_end_matches(','));
        // Prose that starts with a dash.
        if own.len() > 3 {
            return None;
        }
        if !own.is_empty() {
            values = own
                .iter()
                .filter(|word| !word.starts_with('-'))
                .map(|word| value(word))
                .filter(|value| !value.name.is_empty())
                .collect();
        }
        rest = rest[end..].trim_start_matches([',', ' ', '|', '/']);
    }
    (!names.is_empty() && rest.is_empty()).then_some((names, values))
}

/// `<FILE>`, `[=WHEN]`, `{a,b}`, `[a|b]`, `string`, `<KEY=VALUE>...`.
fn value(text: &str) -> Value {
    let is_optional = regex!(r"^=?\[[^\]]*\](?:\.\.\.)?$").is_match(text) && !text.contains('|');
    let is_repeated =
        text.contains("...") || ["strings", "stringArray", "stringSlice", "list"].contains(&text);
    let text = text.replace("...", "");
    let bare = text.trim_matches(|c: char| " =[]<>".contains(c));
    let choices = alternatives(bare);
    let name = if choices.is_empty() {
        bare.replace(['<', '>', '[', ']'], "").to_lowercase()
    } else {
        "value".to_string()
    };
    Value {
        name,
        choices,
        is_optional,
        is_repeated,
    }
}

/// `{a,b}` or `a|b`.
fn alternatives(text: &str) -> Vec<String> {
    let inner = text.trim_start_matches('{').trim_end_matches('}');
    let separator = if inner.contains('|') {
        '|'
    } else if inner.len() < text.len() {
        ','
    } else {
        return Vec::new();
    };
    words(inner, separator)
}

fn words(list: &str, separator: char) -> Vec<String> {
    let words: Vec<String> = list
        .split(separator)
        .map(|word| {
            word.trim()
                .trim_matches(['"', '\'', '`', '<', '>'])
                .to_string()
        })
        .collect();
    let is_word = |w: &String| regex!(r"^[A-Za-z0-9][\w.+:/-]*$").is_match(w);
    if words.len() > 1 && words.iter().all(is_word) {
        words
    } else {
        Vec::new()
    }
}

/// In a description: `[possible values: a, b]`, `(choices: a, b)`, `{a|b}`,
/// `(a|b)`.
fn choices(description: &str) -> Vec<String> {
    let listed = regex!(r"(?i)[\[(](?:possible values|choices|one of)[:=]?\s*([^\])]+)[\])]");
    if let Some(found) = listed.captures(description) {
        return words(&found[1], if found[1].contains('|') { '|' } else { ',' });
    }
    regex!(r"[({]([^(){}\s]+\|[^(){}\s]+)[)}]")
        .captures(description)
        .map(|found| words(&found[1], '|'))
        .unwrap_or_default()
}

/// ```text
/// Possible values:
/// - always: Even without a terminal
/// ```
fn listed_choices<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    lines
        .map(str::trim)
        .skip_while(|line| !line.eq_ignore_ascii_case("possible values:"))
        .skip(1)
        .filter_map(|line| line.strip_prefix("- "))
        .map(|line| line.split(':').next().unwrap_or(line).trim().to_string())
        .filter(|word| !word.is_empty() && !word.contains(' '))
        .collect()
}

// --- Commands ---------------------------------------------------------------

/// The heading of a section, in lower case.
fn heading(line: &str) -> Option<String> {
    let text = line.trim_end();
    let is_heading = !text.is_empty()
        && indent(text) == 0
        && !text.contains("  ")
        && (text.ends_with(':') || !text.contains(|c: char| c.is_lowercase()));
    is_heading.then(|| text.trim_end_matches(':').to_lowercase())
}

fn commands(lines: &[&str]) -> Vec<Entry> {
    let mut found: Vec<Entry> = Vec::new();
    let mut in_commands = false;
    let mut in_arguments = false;
    let mut item_indent = None;
    // argparse: `{build,test}`, with the commands indented below.
    let mut group: Vec<String> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if indent(line) == 0 {
            let heading = heading(line).unwrap_or_default();
            in_commands = regex!(r"\b(sub)?commands?( \(.*\))?$").is_match(&heading);
            in_arguments = heading == "positional arguments";
            item_indent = None;
            group.clear();
            continue;
        }
        if !(in_commands || in_arguments) || is_option(line) {
            continue;
        }
        let (left, _) = columns(line);
        if left.starts_with('{') {
            group = alternatives(left);
            item_indent = None;
            continue;
        }
        if indent(line) != *item_indent.get_or_insert(indent(line)) {
            continue;
        }
        let names: Vec<String> = left
            .split(',')
            .map(|name| name.trim().trim_end_matches(['*', ':']).to_string())
            .collect();
        let is_name = |name: &String| regex!(r"^[A-Za-z0-9][\w.:+-]*$").is_match(name);
        let is_command = in_commands && group.is_empty() || group.contains(&names[0]);
        if !is_command || !names.iter().all(is_name) || names[0] == "help" {
            continue;
        }
        if !found.iter().any(|entry| entry.names[0] == names[0]) {
            found.push(Entry {
                names,
                description: description(&lines[i..]),
            });
        }
    }
    found
}

// --- Positional arguments ---------------------------------------------------

/// From the usage line, the only place where every layout has them.
fn positionals(lines: &[&str], path: &[String]) -> Vec<Value> {
    let Some(usage) = usage(lines) else {
        return Vec::new();
    };
    // Whatever the program calls itself, the last word of the path ends it.
    let last = path.last().map_or("", String::as_str);
    let Some(rest) = usage
        .split_whitespace()
        .position(|word| word.rsplit('/').next() == Some(last))
        .map(|at| usage.split_whitespace().skip(at + 1).collect::<Vec<_>>())
    else {
        return Vec::new();
    };
    let mut args: Vec<Value> = Vec::new();
    for word in groups(&rest.join(" ")) {
        if word == "..." {
            if let Some(last) = args.last_mut() {
                last.is_repeated = true;
            }
            continue;
        }
        let bare = word.replace("...", "");
        let is_bracketed = bare.starts_with(['[', '<', '{']);
        let is_shouted = !bare.contains(|c: char| c.is_lowercase());
        let inner = bare.trim_matches(|c: char| "[]<>. ".contains(c));
        let is_placeholder = [
            "options",
            "option",
            "flags",
            "command",
            "subcommand",
            "args",
        ]
        .contains(&inner.to_lowercase().as_str());
        if inner.is_empty()
            || inner.starts_with('-')
            || is_placeholder
            || !(is_bracketed || is_shouted)
        {
            continue;
        }
        let mut value = value(&word);
        // argparse: `[file ...]`, `file [file ...]`.
        value.name = value.name.trim().to_string();
        if value.name.contains([' ', '|', '(', ')', '+'])
            || !value.name.contains(char::is_alphanumeric)
        {
            continue;
        }
        match args.last_mut() {
            Some(last) if last.name == value.name => last.is_repeated |= value.is_repeated,
            _ => args.push(value),
        }
    }
    args
}

/// The first usage line, without the word, with what is wrapped joined.
fn usage(lines: &[&str]) -> Option<String> {
    let at = lines
        .iter()
        .position(|line| line.to_lowercase().starts_with("usage"))?;
    let first = lines[at][5..].trim_start_matches(':').trim();
    let mut text = first.to_string();
    let wrapped = lines[at + 1..]
        .iter()
        .take_while(|line| indent(line) > 0 && !is_option(line));
    for line in wrapped {
        if first.is_empty() && !text.is_empty() {
            break;
        }
        // Another way to call it, unless it goes on with this one.
        if !first.is_empty() && !line.trim_start().starts_with(['[', '<', '{']) {
            break;
        }
        text = format!("{text} {}", line.trim()).trim().to_string();
    }
    Some(text)
}

/// Words, with everything between brackets as one.
fn groups(text: &str) -> Vec<String> {
    let mut found = vec![String::new()];
    let mut depth = 0;
    for c in text.chars() {
        match c {
            '[' | '<' | '{' | '(' => depth += 1,
            ']' | '>' | '}' | ')' => depth -= 1,
            _ => {}
        }
        if c == ' ' && depth <= 0 {
            found.push(String::new());
        } else {
            found.last_mut().expect("never empty").push(c);
        }
    }
    found.retain(|word| !word.is_empty());
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str, path: &str) -> Help {
        let path: Vec<String> = path.split(' ').map(str::to_string).collect();
        parse(text, &path)
    }

    /// `-o --output <file:a,b?+> description`, one per line.
    fn show(help: &Help) -> String {
        let value = |v: &Value| {
            format!(
                "<{}{}{}{}{}>",
                v.name,
                if v.choices.is_empty() { "" } else { ":" },
                v.choices.join(","),
                if v.is_optional { "?" } else { "" },
                if v.is_repeated { "+" } else { "" }
            )
        };
        let mut lines = Vec::new();
        for c in &help.commands {
            lines.push(format!("{} | {}", c.names.join(" "), c.description));
        }
        for o in &help.options {
            let v: String = o.values.iter().map(|v| format!(" {}", value(v))).collect();
            lines.push(format!("{}{v} | {}", o.names.join(" "), o.description));
        }
        lines.extend(help.args.iter().map(value));
        lines.join("\n")
    }

    #[test]
    fn clap() {
        let help = read(
            "\x1b[1mtree-sitter 0.26.8\x1b[0m

Usage: tree-sitter [OPTIONS] <COMMAND>

Commands:
  init-config     Generate a default config file
  build, b        Compile a parser
                  and link it
  help            Print this message

Options:
      --cwd-file <CWD_FILE>  Write the cwd on exit to this file
      --color <WHEN>         Coloring [default: auto] [possible values: auto, always, never]
  -D, --define <KEY=VALUE>...  Set a value
  -h, --help                 Print help
",
            "tree-sitter",
        );
        assert_eq!(
            show(&help),
            "init-config | Generate a default config file
build b | Compile a parser and link it
--cwd-file <cwd_file> | Write the cwd on exit to this file
--color <when:auto,always,never> | Coloring [default: auto] [possible values: auto, always, never]
-D --define <key=value+> | Set a value
-h --help | Print help"
        );
    }

    #[test]
    fn clap_long_help() {
        let help = read(
            "Usage: rg [OPTIONS] PATTERN [PATH ...]

Options:
  -e, --regexp <PATTERN>
          A pattern to search for. This option can be given
          multiple times.

          --files is something else.

      --color <WHEN>
          Controls when to use color

          Possible values:
          - never:  No color
          - always: Color

  -q
",
            "rg",
        );
        assert_eq!(
            show(&help),
            "-e --regexp <pattern> | A pattern to search for. This option can be given multiple times.
--color <when:never,always> | Controls when to use color
-q | 
<pattern>
<path?+>"
        );
    }

    #[test]
    fn cobra() {
        let help = read(
            "Create and run a new container

Usage:  docker run [OPTIONS] IMAGE [COMMAND] [ARG...]

Aliases:
  docker container run, docker run

Options:
      --cgroupns string                  Cgroup namespace to use
                                         (host|private)
                                         'host':    Run the container in
                                         the Docker host's
                                         --privileged namespace
  -a, --attach list                      Attach to STDIN
  -d, --detach                           Run in background
",
            "docker run",
        );
        assert_eq!(
            show(&help),
            "--cgroupns <string:host,private> | Cgroup namespace to use (host|private) 'host': Run the \
             container in the Docker host's --privileged namespace
-a --attach <list+> | Attach to STDIN
-d --detach | Run in background
<image>
<arg?+>"
        );
        let help = read(
            "Work with GitHub

USAGE
  gh <command> <subcommand> [flags]

CORE COMMANDS
  auth:          Authenticate gh
  pr:            Manage pull requests

Basic Commands (Beginner):
  create          Create a resource

FLAGS
  -s, --state string      Filter by state: {open|closed} (default \"open\")
      --help              Show help

EXAMPLES
  $ gh issue create
",
            "gh",
        );
        assert_eq!(
            show(&help),
            "auth | Authenticate gh
pr | Manage pull requests
create | Create a resource
-s --state <string:open,closed> | Filter by state: {open|closed} (default \"open\")
--help | Show help"
        );
    }

    #[test]
    fn argparse() {
        let help = read(
            "usage: python3 -m http.server [-h] [-b ADDRESS] [-d DIRECTORY]
                              [--mode {fast,slow}]
                              [port] [file ...]

positional arguments:
  port                  bind to this port (default: 8000)

options:
  -h, --help            show this help message and exit
  -b ADDRESS, --bind ADDRESS
                        bind to this address
  -d, --directory DIRECTORY
                        serve this directory
  --mode {fast,slow}    how
",
            "http.server",
        );
        assert_eq!(
            show(&help),
            "-h --help | show this help message and exit
-b --bind <address> | bind to this address
-d --directory <directory> | serve this directory
--mode <value:fast,slow> | how
<port?>
<file?+>"
        );
        let help = read(
            "usage: tool [-h] {build,test} ...

positional arguments:
  {build,test}  what to do
    build       Build it
    test        Test it

options:
  -h, --help    show this
",
            "tool",
        );
        assert_eq!(
            show(&help),
            "build | Build it\ntest | Test it\n-h --help | show this"
        );
    }

    #[test]
    fn gnu() {
        let help = read(
            "Usage: grep [OPTION]... PATTERNS [FILE]...
Search for PATTERNS in each FILE.

Pattern selection:
  -E, --extended-regexp     PATTERNS are extended
  -e, --regexp=PATTERNS     use PATTERNS for matching
      --color[=WHEN],
      --colour[=WHEN]       use markers;
                            WHEN is 'always', 'never', or 'auto'
  -NUM                      same as --context=NUM
- not an option, but prose about something
Report bugs to: bug-grep@gnu.org
",
            "grep",
        );
        assert_eq!(
            show(&help),
            "-E --extended-regexp | PATTERNS are extended
-e --regexp <patterns> | use PATTERNS for matching
--color <when?> | 
--colour <when?> | use markers; WHEN is 'always', 'never', or 'auto'
-NUM | same as --context=NUM
<patterns>
<file?+>"
        );
    }

    #[test]
    fn oddities() {
        let help = read(
            "Usage: x [OPTIONS]

      --rawfile name file    set $name to the contents of file
  -P, --paths [TYPES:]PATH   where to put files
  -f, --force --hostname     Used with --hostname
  -m, --max <n> <m>          Between
",
            "x",
        );
        assert_eq!(
            show(&help),
            "--rawfile <name> <file> | set $name to the contents of file
-P --paths <types:path> | where to put files
-f --force | Used with --hostname
-m --max <n> <m> | Between"
        );
        let help = read(
            "USAGE: list-windows [-h|--help] (--workspace <w>...|--monitor <m>)
                    [--pid <pid>] [--count] <id>
   OR: list-windows --all",
            "aerospace list-windows",
        );
        assert_eq!(
            show(&help),
            "-h --help | \n--pid <pid> | \n--count | \n<id>"
        );
    }

    #[test]
    fn survives_anything() {
        for text in [
            "",
            "usage",
            "usage:",
            "-",
            "--",
            "  {",
            "Commands:\n  ,\n  é é  é",
            "é",
        ] {
            read(text, "x");
        }
    }
}
