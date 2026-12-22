//! Commands that run another command (`sudo`, `time`, `nohup`): find where
//! the inner command starts so completion can restart there.

use gc_buffer::{is_assignment, CommandContext};

use crate::specs::{self, CompletionSpec};

/// How many wrappers are unwrapped (`sudo nice time git …`) before giving up.
pub(crate) const MAX_WRAPPER_DEPTH: usize = 4;

/// A wrapper the specs don't describe: it has none, or its spec doesn't mark
/// the command argument.
pub(crate) struct Wrapper {
    name: &'static str,
    /// How many positional arguments come before the command.
    pub(crate) command_at: usize,
    /// Options that take a separate value. Unused when there is a spec, which
    /// lists them itself.
    value_flags: &'static [&'static str],
}

const WRAPPERS: &[Wrapper] = &[
    wrapper("builtin", 0, &[]),
    wrapper("caffeinate", 0, &[]),
    wrapper("doas", 0, &["-C", "-u"]),
    // Its spec has an optional NAME=value argument first; assignments are
    // skipped anyway.
    wrapper("env", 0, &[]),
    wrapper("gtimeout", 1, TIMEOUT_FLAGS),
    wrapper("nice", 0, &["-n", "--adjustment"]),
    wrapper("nohup", 0, &[]),
    // Its spec marks the count as the command.
    wrapper("repeat", 1, &[]),
    wrapper("timeout", 1, TIMEOUT_FLAGS),
    wrapper("watch", 0, &["-n", "--interval", "-q", "--equexit"]),
];

const TIMEOUT_FLAGS: &[&str] = &["-k", "--kill-after", "-s", "--signal"];

const fn wrapper(
    name: &'static str,
    command_at: usize,
    value_flags: &'static [&'static str],
) -> Wrapper {
    Wrapper {
        name,
        command_at,
        value_flags,
    }
}

pub(crate) fn builtin(name: &str) -> Option<&'static Wrapper> {
    WRAPPERS.iter().find(|w| w.name == name)
}

/// The context of the command `ctx` wraps, or `None` when it wraps none or
/// the cursor isn't past it yet. A wrapper without a spec has nothing else to
/// offer for the command word itself, so there the context is the command
/// position; for one with a spec, `resolve_spec` asks for commands.
pub(crate) fn inner_context(
    ctx: &CommandContext,
    spec: Option<&CompletionSpec>,
) -> Option<CommandContext> {
    let start = match spec {
        Some(spec) => specs::inner_command_index(spec, &ctx.args)?,
        None => inner_command_index(builtin(ctx.command.as_deref()?)?, ctx)?,
    };
    let command = ctx.args.get(start).cloned();
    if command.is_none() && ctx.attached_flag().is_some() {
        // `timeout --signal=`: a value of the wrapper's own flag.
        return None;
    }
    let args = ctx.args.get(start + 1..).unwrap_or_default().to_vec();
    Some(CommandContext {
        word_index: if command.is_some() { args.len() + 1 } else { 0 },
        preceding_flag: ctx.preceding_flag.clone().filter(|_| !args.is_empty()),
        command,
        args,
        ..ctx.clone()
    })
}

fn inner_command_index(wrapper: &Wrapper, ctx: &CommandContext) -> Option<usize> {
    let mut positionals = 0;
    let mut flags_done = false;
    let mut args = ctx.args.iter().enumerate();
    while let Some((idx, arg)) = args.next() {
        if arg == "--" && !flags_done {
            flags_done = true;
        } else if arg.starts_with('-') && !flags_done {
            if wrapper.value_flags.contains(&arg.as_str()) {
                // Cursor on the value: not a command.
                args.next()?;
            }
        } else if is_assignment(arg) {
        } else if positionals == wrapper.command_at {
            return Some(idx);
        } else {
            positionals += 1;
        }
    }
    let on_command = positionals == wrapper.command_at && !ctx.is_flag && !ctx.in_redirect;
    on_command.then_some(ctx.args.len())
}

#[cfg(test)]
mod tests {
    use gc_buffer::parse_command_context;

    use super::*;

    fn inner(buffer: &str) -> Option<(Option<String>, Vec<String>, usize)> {
        let ctx = parse_command_context(buffer, buffer.len());
        inner_context(&ctx, None).map(|c| (c.command, c.args, c.word_index))
    }

    fn command(name: &str, args: &[&str]) -> Option<(Option<String>, Vec<String>, usize)> {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let word_index = args.len() + 1;
        Some((Some(name.to_string()), args, word_index))
    }

    #[test]
    fn finds_the_command_past_flags_and_their_values() {
        assert_eq!(inner("nohup git push "), command("git", &["push"]));
        assert_eq!(inner("nice -n 10 git "), command("git", &[]));
        assert_eq!(inner("nice -10 git "), command("git", &[]));
        assert_eq!(inner("timeout 5s git "), command("git", &[]));
        assert_eq!(inner("timeout -s KILL 5s git "), command("git", &[]));
        assert_eq!(inner("watch -n 2 -- git log "), command("git", &["log"]));
        assert_eq!(inner("doas A=1 git "), command("git", &[]));
    }

    #[test]
    fn the_command_word_itself_is_a_command_position() {
        let position = Some((None, vec![], 0));
        assert_eq!(inner("nohup "), position);
        assert_eq!(inner("nohup gi"), position);
        assert_eq!(inner("timeout 5s gi"), position);
    }

    #[test]
    fn other_slots_are_not_the_command() {
        assert_eq!(inner("timeout 5"), None);
        assert_eq!(inner("nice -n "), None);
        assert_eq!(inner("nohup --he"), None);
        assert_eq!(inner("nohup > "), None);
        assert_eq!(inner("git "), None);
    }
}
