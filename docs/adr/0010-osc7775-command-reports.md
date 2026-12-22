# 0010. OSC 7775 command reports and authenticated shell reports

- **Status:** Accepted
- **Date:** 2026-12-22
- **Supersedes:** —
- **Superseded by:** —

## Context

Ranking and suggestions get better when Ghost Complete knows which commands
ran, where, and whether they worked. Only the shell knows that. The proxy sees
keystrokes and output, and the prompt marks (OSC 133, OSC 7771) carry no
command line.

The other private frames (7772 buffer, 7773 environment, 7774 diagnostics)
were trusted as they came. Whatever is printed to the terminal can contain
them, for example `cat` of a file somebody else wrote. A forged one lasts only
until the next real one, which is harmless for the buffer. It is not for the
environment: generators run the programs its `PATH` finds, so output that
arrives while the prompt is shown could choose what we run. And a forged
command report would be stored and suggested later. The user could then run
it.

## Decision

The zsh integration reports each command with OSC `7775`:

```
\e]7775;<nonce>;start;<percent-encoded command line>\a
\e]7775;<nonce>;end;<exit status>\a
```

`start` comes from `preexec`, `end` from `precmd`. The command line is encoded
as in [ADR 0003](0003-osc7772-buffer-framing.md). The proxy strips the frames,
like all 777x ones, adds the directory it knows from OSC 7, and measures the
duration.

### The nonce

- The proxy makes one per session, from 16 random bytes, and passes it to the
  shell in `GHOST_COMPLETE_NONCE`. The parser drops frames without it.
- `init.zsh`, or `ghost-complete.zsh` when that is sourced alone, moves it to a
  shell parameter that is not exported and unsets the variable. Programs the
  user runs don't find it in their environment.
- `exec zsh` replaces the shell and would lose it. `preexec` exports it again
  when the command starts with `exec`, and the next `precmd` takes it back.
- Environment reports carry it as well: `\e]7773;<nonce>;<environment>\a`.
- Buffer reports have it at the end: `\e]7772;<cursor>;<buffer>;<nonce>\a`.
  Without it they count for the popup only, not for the ghost text, which the
  right arrow would send to whatever program printed the forged frame.

This stops output from forging reports. It does not stop code that runs in the
user's shell, a program started with `exec`, whatever `.zshrc` runs before it
sources `init.zsh`, or a process that can read the shell's memory. Those can
already do anything the user can.

### Pairing

An `end` counts only after a `start`, and a `start` replaces one still open.
We don't use the prompt marks to decide whether a frame is plausible: the
terminal's own zsh integration sends its marks from its own hooks, in an order
we don't control.

### What is not reported

The shell leaves out, before anything is sent:

- lines with a leading space, and aliases that expand to one, whether or not
  `HIST_IGNORE_SPACE` is set
- lines that match `HISTORY_IGNORE`
- everything while zsh saves no history (`HISTFILE` empty or `SAVEHIST` 0)
- lines longer than 4096 characters

The proxy leaves out what matches `[history] ignore`. An invalid regex there is
a config error, not an empty one, because the user meant to hide something.
Command lines are never written to a log, only their length.

### Storage

`commands.jsonl` in the state directory, readable only by the user, one JSON
object per line. Sessions append under a file lock. At 1 MiB the file becomes
`commands.1.jsonl`, replacing the previous one. `ghost-complete forget` deletes
both, and the frecency data.

## Consequences

- Only zsh reports commands. bash and fish would need the same hooks.
- A shell started inside the session (`zsh`, `ssh`, `sudo -s`) has no nonce, so
  its commands are not recorded, and generators keep using the environment of
  the outer shell.
- Setting `record = true` in a running session takes effect in new terminals.
  Setting it to `false` works at once.

## Alternatives considered

- **Reading `~/.zsh_history`.** It has no exit status and no directory, and
  duration only with `EXTENDED_HISTORY`.
- **Trusting frames between the prompt marks only.** The output of a command is
  also between two marks, which is where forged frames come from.
- **A side channel (a socket or an extra file descriptor).** Nothing on the
  screen could reach it, but it needs a second connection to keep in step with
  the output, and an inherited descriptor is as visible to programs as an
  environment variable.
- **SQLite.** A dependency and a larger binary for a file that is read once per
  session and appended to otherwise.
