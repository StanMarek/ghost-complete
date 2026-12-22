# 0008. Contain panics and fall back to passthrough

- **Status:** Accepted
- **Date:** 2026-12-22
- **Supersedes:** —
- **Superseded by:** —

## Context

Ghost Complete sits between the terminal and the shell, so a bug in a popup
could take down a session with unsaved work in it. Before this decision, a
panic while the handler or parser lock was held poisoned the lock, and the I/O
tasks treated a poisoned lock as a lost terminal: the shell was hung up. A panic
in a spawned task ended that task without a trace. Nothing recorded either.

## Decision

Catch panics at the edges of the suggestion path, and on the first one switch
the whole session to forwarding bytes unchanged.

- **Passthrough lasts for the session.** The panic may have left the handler
  half way through a change. Rebuilding it would mean trusting the code that
  just crashed, on the same input. A new tab is cheap.
- **Single providers are the exception.** They run in their own futures and
  share no state with the popup, so only the one that crashed is turned off.
- **The panic hook takes no lock.** It runs on the panicking thread, which may
  hold any of ours. What it needs is published ahead of time in atomics.
- **Reports leave out anything that could quote the command line.** Panic
  messages are included only if they are literals, or one of the standard
  library's index checks, which contain only numbers. Log events are included
  as source locations, without their text.
- **`panic = "abort"` is ruled out** for release builds: containment needs
  unwinding.

## Consequences

- A crash in the popup costs completions, not the shell.
- Reports are less convenient to read than raw logs: the reader has to look the
  locations up in the source. In exchange, users can attach them to a public
  issue without checking them first.
- Release binaries are stripped, so backtraces are addresses. The report has
  the load address, to resolve them against an unstripped build of that commit.
- New code that runs on the suggestion path in a task of its own has to go
  through `crash::contain` or `crash::contain_future`.
- A crash of the main loop still loses the shell session: the plain shell that
  takes over is a new one.
