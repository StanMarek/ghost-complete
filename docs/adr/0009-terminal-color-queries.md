# 0009. Sharing the terminal's color reports

- **Status:** Accepted
- **Date:** 2026-12-22
- **Supersedes:** —
- **Superseded by:** —

## Context

`theme.preset = "auto"` needs the terminal's background color. The terminal
tells it in reply to `OSC 11 ; ?`, and terminals with color-scheme reports
(DECSET 2031) send `CSI ? 997 ; Ps n` when the scheme changes. Both arrive on
the proxy's stdin, mixed with keystrokes, and neither says who asked. Programs
behind the proxy (Neovim, fish, delta) use the same sequences.

Taking a report that a program waits for breaks that program. Passing on a
report that only the proxy asked for types it into the shell's command line.
Cursor position reports have the same problem, and the same solution.

## Decision

The proxy records every query, its own and those it sees programs send, and
hands each report to whoever asked for it (`ColorQueries` in `gc-parser`).

- **Background replies** go through a queue in the order the queries were
  sent, because terminals answer in order.
  - A reply that nobody is known to have asked for is forwarded.
  - The proxy's own query never expires, so a very late reply is not typed
    into the shell. After 30 seconds it does give way to a newer query from a
    program, whose reply it would otherwise take.
  - Replies are only recognised while a query is outstanding. The rest of the
    time their bytes are ordinary input, forwarded unchanged.
- **Color-scheme reports** can be for both sides. The proxy turns them on with
  the first query and leaves them on until it exits. A program gets them if it
  turned them on, asked for one report (`CSI ? 996 n`), or asked whether they
  are on (DECRQM). The last case matters because the answer is "yes" on
  account of the proxy, and Neovim then doesn't turn them on itself. When a
  program turns them off, the proxy turns them on again.
- **A color-scheme report only triggers a new background query.** It names the
  scheme the system prefers, which a terminal with one fixed theme ignores.
- **Nothing waits for a reply.** The dark theme applies until one arrives.

## Consequences

- With any other preset the proxy sends none of these sequences, and reports
  for programs pass through as before.
- An unfinished reply at the end of a read is held until the next read. A lone
  Escape never is, so if a reply is split right after its first byte, that ESC
  reaches the shell as a key press and the rest is still consumed.
- In the first second after a query, Alt+] is held until the next key when the
  terminal hasn't answered yet, because it is also how a reply starts.
- Queries that a program hides from the parser, for example inside a tmux
  passthrough sequence, are not recorded. Their replies are forwarded unless
  the proxy's own query is outstanding at that moment.
- If the proxy is killed, color-scheme reports stay on in the terminal.
