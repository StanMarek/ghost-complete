# Configuration Reference

Ghost Complete reads its configuration from `~/.config/ghost-complete/config.toml`. All fields are optional — unset values use their defaults.

Run `ghost-complete install` to generate a default config with all fields documented as comments.

## Sections

### `[trigger]`

Controls when the autocomplete popup appears.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `auto_chars` | char[] | `[' ', '/', '-', '.']` | Characters that trigger suggestion after typing |
| `delay_ms` | integer | `150` | Milliseconds to wait after typing pauses before showing suggestions. Set to `0` to disable debounce (trigger immediately). |
| `auto_trigger` | boolean | `true` | When `false`, disables all automatic popup triggers. Only the manual keybinding opens the popup. |

```toml
[trigger]
auto_chars = [' ', '/', '-', '.']
delay_ms = 150
auto_trigger = true
```

### `[popup]`

Controls the popup appearance.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `max_visible` | integer | `10` | Maximum number of suggestions shown at once |
| `borders` | bool | `false` | Draw a border around the popup |
| `feedback_dismiss_ms` | integer | `1200` | Milliseconds to keep Empty/Error feedback visible. Set to `0` to disable auto-dismiss. Values above `10000` are clamped. |
| `spinner` | bool | `true` | Animate Loading feedback when the popup is wide enough |
| `show_provider_errors` | bool | `false` | Show provider names in error feedback. Disabled by default for shared-screen privacy. |
| `render_block_ms` | integer | `80` | Maximum time in milliseconds to block before painting sync results while waiting for the first high-priority async generator. Set to `0` to paint immediately. Clamped to `[0, 300]`. |
| `min_width` | integer | `20` | Lower bound for popup width in display columns. Clamped to `[10, 500]`. If `max_width` is lower after normalization, `max_width` is raised to `min_width`. |
| `max_width` | integer | `60` | Upper bound for popup width in display columns. Clamped to `[min_width, 500]` and additionally to the live `screen_cols` at render time. Bump this on wide terminals to give descriptions more room before the truncation ellipsis (`…`) kicks in. |
| `description_box` | string | `"off"` | Adjacent description box mode. `"off"` keeps the legacy inline-truncated behavior. `"side"` renders a wrapped multi-line box next to the main popup for the selected suggestion when the inline description would be hidden or truncated. The box is capped by `description_box_lines` and available rows; short descriptions that already fit don't trigger it. Falls back to a stacked-below box when there's no horizontal room, and to inline truncation when neither fits. |
| `description_box_max_width` | integer | `60` | Maximum width (display columns) for the description box. Clamped to `[20, 200]`. The actual rendered width adapts to the columns remaining beside the main popup. |
| `description_box_lines` | integer | `5` | Maximum wrapped lines in the description box. Long descriptions are hard-truncated with an ellipsis on the final line. `0` resets to default `5`; values above `20` are clamped to `20`. |
| `description_box_debounce_ms` | integer | `80` | Debounce window (ms) for description-box updates on selection change. Holding arrow keys causes the box to update at most once per window, avoiding flicker. Set to `0` to disable debounce. Clamped to `[0, 500]`. |
| `preview` | bool | `false` | Preview the selected file, directory or git branch in the description box, see [Previews](#previews). |
| `preview_lines` | integer | `10` | Maximum preview lines. `0` resets to default `10`; values above `40` are clamped to `40`. |
| `preview_files` | bool | `true` | With `preview`, show the first lines of files. |
| `preview_directories` | bool | `true` | With `preview`, show the entries of directories. |
| `preview_branches` | bool | `true` | With `preview`, show the last commit of git branches. |
| `tab_accepts_top` | bool | `false` | When `true`, the accept key (Tab) accepts the top-ranked suggestion even when you haven't navigated yet, instead of forwarding a literal tab to the shell. Restores the Fig/Kiro "type, glance, Tab" flow without the extra arrow-key press. Only the `accept` action is affected: with the default bindings the `accept_and_enter` action (Enter) is a separate binding and still runs the command line, so a stray Enter never silently accepts the top suggestion. (If you rebind the `accept` action itself onto Enter, Enter becomes the accept key and will accept the top item.) |
| `wrap_navigation` | bool | `false` | When `true`, moving up from the first suggestion (or with nothing selected) selects the last one, and moving down from the last selects the first. When `false`, up on the first suggestion clears the selection and down on the last does nothing. Page movement never wraps. |
| `icons` | string | `"nerd"` | Icons in front of the suggestions. `"nerd"` needs a [Nerd Font](https://www.nerdfonts.com/); `"ascii"` uses plain characters that every font has; `"none"` removes the icon column. Destructive suggestions show `!` instead of an icon in every mode. Replace single icons with [`[theme.icons]`](#themeicons). |
| `ghost_text` | string | `"off"` | Show the rest of the line after the cursor, see [Ghost text](#ghost-text). `"with_popup"` shows it along with the popup, `"only"` opens the popup just with the `trigger` key. |

```toml
[popup]
max_visible = 10
borders = false
feedback_dismiss_ms = 1200
spinner = true
show_provider_errors = false
render_block_ms = 80
min_width = 20
max_width = 60
description_box = "off"
description_box_max_width = 60
description_box_lines = 5
description_box_debounce_ms = 80
preview = false
preview_lines = 10
preview_files = true
preview_directories = true
preview_branches = true
tab_accepts_top = false
wrap_navigation = false
icons = "nerd"
ghost_text = "off"
```

Popup width is content-driven (sized to the longest visible suggestion) and clamped to `[min_width, max_width]`. Descriptions that don't fit are truncated with a single-column ellipsis (`…`). Set `description_box = "side"` to surface a wrapped description when the inline description would be hidden or truncated. The box is capped by `description_box_lines` and available rows without permanently widening the main popup.

#### Ghost text

```toml
[popup]
ghost_text = "with_popup"
```

shows in dim letters after the cursor what the line most likely becomes. Press → to insert it, or bind `accept_word` to insert it word by word. The text is

1. the selected suggestion of the popup. → accepts it like Tab, with a space after it;
2. otherwise the command from your history that starts with the line. What you usually run in this repository, and after the previous command, comes first, as in [`[suggest.ranking]`](#suggestranking);
3. otherwise the top suggestion of the popup, or in the mode `only` the word if nothing else fits: `git cherry-` becomes `git cherry-pick`.

It appears only at the end of a line, stops before a right prompt, and is cut off with `…` at the edge of the terminal; → still inserts all of it. `max_history_results = 0` leaves the history out here, too. The color is the `ghost_text` field of `[theme]`.

Ghost text needs the zsh integration of this version. If none appears after an upgrade, run `ghost-complete install` and open a new terminal.

zsh-autosuggestions does the same in the same place, so use one of them. `ghost-complete doctor` warns when both are on.

#### Previews

Previews need the description box, so turn on both:

```toml
[popup]
description_box = "side"
preview = true
```

| Selected | Preview |
|----------|---------|
| File | The first lines, or the size of a binary file |
| Directory | Its entries, hidden ones last |
| Git branch | The last commit's subject, author and date, and how far the branch is ahead of or behind its upstream |

The status of a Docker container or a Kubernetes pod is part of its description, which the box shows in full anyway.

Previews load in the background and never hold up the popup. Control characters are removed. At most 16 kB of a file are read, only regular files are opened, and files that iCloud hasn't downloaded stay that way. A preview shows what is in a file just by selecting it, so think of `.env` files before turning it on while sharing your screen; `preview_files = false` keeps the other two.

### `[suggest]`

Controls the suggestion engine behavior.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `max_results` | integer | `50` | Maximum total candidates to consider |
| `max_history_results` | integer | `5` | Maximum history entries shown in popup. Set to `0` to disable history. |
| `generator_timeout_ms` | integer | `5000` | Per-invocation timeout (milliseconds) for script and git generators. |
| `match_mode` | string | `"fuzzy"` | How the typed query filters candidates. `"fuzzy"` matches characters as an in-order subsequence (`gco` → `git checkout`); `"substring"` requires the characters to appear contiguously (`cl` → `clone`, `include`, but not `calendar`). Space-separated words are matched as independent substrings. Requires a restart. |

```toml
[suggest]
max_results = 50
max_history_results = 5
generator_timeout_ms = 5000
match_mode = "fuzzy"  # or "substring" for contiguous matching
```

Shell history loads up to 10,000 entries.

### `[suggest.ranking]`

Suggestions are ordered by how well they match what you type, and by what you use. These weights set how much the commands you ran count (see [`[history]`](#history)):

| Field | Type | Default | Counts uses |
|-------|------|---------|-------------|
| `directory` | integer | `60` | In the same git repository, or in the same directory outside of one |
| `project` | integer | `15` | In other projects of the same type, told by `Cargo.toml`, `package.json`, `go.mod`, `Makefile` or `pyproject.toml` |
| `global` | integer | `30` | Anywhere, the same directory included |
| `sequence` | integer | `60` | Right after the command that ran last. After `git add`, `git ` puts `commit` first if that is what you usually run next. |

A weight is the score for one use. It grows with the logarithm of the number of uses, and a use counts half after three days. `0` turns a weight off, the maximum is `1000`. For comparison, each typed character that matches is worth about 16 to 30, and accepting a suggestion from the popup adds 100.

Uses count for the command and subcommand they were typed after: `feature-x` in `git checkout feature-x` raises that branch for `git checkout`, not for `git merge`. This session's commands count at once, those of other open terminals in the next session.

History lines are also judged by how they ended. A line whose command was never found (`gti status`) is left out. One that failed the last two times, or never worked, goes down. Leaving a command with Ctrl-C is no failure.

To see why suggestions are in this order, run this in the directory in question:

```bash
ghost-complete status --rank "git ch"
```

It lists the score of the first 20 suggestions by these weights; `match` is how well they match, `accepted` how often you accepted them. The command that ran last is the newest one in the log. Results of generators, such as git branches, are not listed. Add `--json` for scripts.

### `[suggest.spec_cache]`

Cache eviction policy for parsed completion specs. Eviction is opt-in; the
default (`idle_ttl_secs = 0`) preserves the lazy-loading layer's "parse
once, hold forever" behavior.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `idle_ttl_secs` | integer | `0` | Seconds after last access before a successfully parsed spec is evicted. `0` disables eviction entirely. |
| `sweep_interval_secs` | integer | `60` | How often the background sweep wakes to scan for idle entries. Ignored when `idle_ttl_secs = 0`. |
| `keep_warm` | string[] | `[]` | Spec aliases that must never be evicted. Aliases match filename stems and `CompletionSpec.name` values, not shell aliases. |
| `max_resident_mb` | integer | `0` | LRU backstop: after TTL eviction, if total estimated resident heap exceeds this cap, evict more entries oldest-access-first until under cap. `0` disables the backstop. |

Recommended recipe:

```toml
[suggest.spec_cache]
idle_ttl_secs = 300
keep_warm = ["git", "cd", "ls", "cargo", "npm", "docker"]
max_resident_mb = 100
```

Trade-off: enabling eviction means a re-parse cost on the next access of an
evicted spec (~150 ms in the AWS worst case, <5 ms for most specs). Shell
forwarding is unaffected; only the popup for that one keystroke is delayed.

Enable this when daemon idle resident memory matters: long-running shells,
modest-RAM machines, or multiple terminals. The default disables eviction
because the lazy-loading layer already keeps idle daemon memory low until a
heavy spec has been parsed.

Hot reload is not supported. Restart the daemon after changing this
section.

### `[suggest.providers]`

Enable or disable individual suggestion providers.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `commands` | bool | `true` | `$PATH` command completions |
| `filesystem` | bool | `true` | File and directory completions |
| `specs` | bool | `true` | Fig-compatible JSON spec completions |
| `git` | bool | `true` | Git context completions (branches, tags, remotes, changed files), [git status markers](#file-rows) on files, and aliases from git config |
| `js_runtime` | bool | `true` | QuickJS evaluator for `requires_js` spec generators. Set `false` to disable JS-backed `post_process`, `script_function`, `custom`, and `token_only` generators while keeping static spec completions. |
| `zoxide_cd` | bool | `true` | Offer the directories [zoxide](https://github.com/ajeetdsouza/zoxide) knows to `cd`, below the local ones. Does nothing when `zoxide` isn't installed. |
| `cobra_probe` | bool | `true` | [For commands without a spec](#commands-without-a-spec): ask Go programs built with cobra |
| `clap_complete` | array | `[]` | [For commands without a spec](#commands-without-a-spec): ask these commands, which must support clap's dynamic completion |
| `zsh_fallback` | bool | `true` | [For commands without a spec](#commands-without-a-spec): use zsh's completion functions |

```toml
[suggest.providers]
commands = true
filesystem = true
specs = true
git = true
js_runtime = true
zoxide_cd = true
cobra_probe = true
clap_complete = []
zsh_fallback = true
```

#### Commands without a spec

For a command that Ghost Complete has no spec for, it asks these in order, and the first that knows the command answers:

1. **The program, if it is built with cobra** (most Go command-line tools). It runs `<command> __complete <words>` with a limit of 300 ms. Only binaries that contain cobra are asked. That is found out by reading the file, not by running it. It runs in the current directory.
2. **The program, if it is listed in `clap_complete`.** Rust tools can answer completions through clap when `COMPLETE=zsh` is set. **Only list commands that support this.** Any other program ignores the variable and runs with the arguments you have typed so far.
3. **zsh's completion functions**, the ones Tab uses. macOS and Homebrew packages come with many. A second zsh runs them out of sight, without your `.zshrc`, and usually answers within 100 ms. It uses the `$fpath` of your shell if `.zshrc` runs `compinit`, otherwise only the functions that come with zsh. Completions that you add with `compdef` or `source <(tool completion zsh)` are not used. Lines containing `$` or backquotes are not passed on, and the functions run in `/`, so that they can't evaluate files of a project just because you type there. Some of them run the command itself to find out what it offers, as they do on Tab. Set `zsh_fallback = false` if you don't want that while you type.

Commands typed with a path (`./tool`) are never asked. The programs run without access to your terminal, and answers are reused for a minute. `ghost-complete status --latency` shows how often each source was asked and how long it took (`cobra_probe`, `clap_complete`, `zsh_completion`). At `--log-level debug`, the log says which one answered.

#### File rows

Files are described by type (`Rust`, `video`, `executable`), and symlinks by
their target. Inside a git repository, the description starts with the file's
status: `modified`, `deleted`, `staged`, `untracked` or `conflicted`. The
`git_*` [theme fields](#theme) set its color.

`git add`, `git diff`, `git restore` and `git checkout --` list the files they
can work on first, from anywhere in the repository.

Status comes from `git status`, which runs in the background and never delays
the popup; its result is reused for a few seconds, longer in repositories where
it is slow. It doesn't write to the index and doesn't run a repository's
`core.fsmonitor` program.

### `[history]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `record` | bool | `true` | Record the commands you run in zsh: the line, directory, time, exit status, duration, and which session it was. |
| `ignore` | string | `""` | Regex of commands that are not recorded. It matches anywhere in the line; use `^` and `$` to match all of it. |

```toml
[history]
ignore = "(?i)password|token|^vault "
```

The records stay on your machine, in `$XDG_STATE_HOME/ghost-complete/commands.jsonl` (or under `~/.local/state`), readable only by you. At 1 MiB the file is renamed to `commands.1.jsonl`, which replaces the one before.

Never recorded, whatever the config says:

- Commands with a leading space, even without zsh's `HIST_IGNORE_SPACE`
- Commands that match zsh's `HISTORY_IGNORE`
- Anything while zsh saves no history (`HISTFILE` is empty or `SAVEHIST` is 0)
- Commands longer than 4096 characters
- Commands in a shell you start inside the session (`zsh`, `ssh`, `sudo -s`)

`ghost-complete forget` deletes the records and the ranking learned from them and from the suggestions you accept. Terminals that are open forget with the next command.

`record = false` works at once. After setting it back to `true`, open a new terminal.

### `[paths]`

Override default file paths.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `spec_dirs` | string[] | `[]` | Directories to load completion specs from. Supports `~` expansion. When empty, the loader auto-detects in this order: `~/.config/ghost-complete/specs/`, then `<exe-dir>/specs`, then `./specs`, with the binary's embedded specs appended as a lowest-precedence safety net. When set, the configured directories are used instead — but if all of them are missing or not directories, the loader falls back to the same auto-detection chain. Read errors from existing configured directories are reported by the spec loader and do not trigger auto-detection fallback. |

```toml
[paths]
spec_dirs = ["~/.config/ghost-complete/specs", "/usr/local/share/ghost-complete/specs"]
```

### `[keybindings]`

Customize keyboard shortcuts. Each value is a key name, or an array of key names that all run the action. An empty array (`[]`) leaves the action without a key. An invalid key name is a startup error: your shell starts without completions (see [Startup errors](#startup-errors)).

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `accept` | string or string[] | `"tab"` | Accept the selected suggestion |
| `accept_and_enter` | string or string[] | `"enter"` | Accept and execute. A destructive suggestion (marked `!`), or one that inserts more than the popup shows, such as `-m '…'`, is only inserted |
| `accept_common_prefix` | string or string[] | `[]` | Insert the longest prefix shared by the listed suggestions that start with the typed word, like zsh's own completion. Fuzzy matches that don't start with the word, and history entries, are ignored. Does nothing when there is no more to insert. |
| `accept_word` | string or string[] | `[]` | Insert only the next word of the selected suggestion, or of the top one when nothing is selected. A path advances one directory at a time (`src/`, then `src/bin/`), a history entry one argument at a time. Press it again to continue with the same suggestion; once all of it is typed, the key accepts it like `accept`. With [ghost text](#ghost-text) and nothing selected, it inserts the next word of that, even while the popup is closed. |
| `accept_ghost_text` | string or string[] | `"arrow_right"` | Insert the [ghost text](#ghost-text). Without any, the key does what it does otherwise |
| `dismiss` | string or string[] | `"escape"` | Dismiss the popup |
| `navigate_up` | string or string[] | `"arrow_up"` | Move selection up |
| `navigate_down` | string or string[] | `"arrow_down"` | Move selection down |
| `page_up` | string or string[] | `"page_up"` | Move selection up one page |
| `page_down` | string or string[] | `"page_down"` | Move selection down one page |
| `first` | string or string[] | `"home"` | Select the first suggestion |
| `last` | string or string[] | `"end"` | Select the last suggestion |
| `toggle_detail` | string or string[] | `[]` | Show or hide the description box (see `description_box`) until the next press or config reload. The box appears for a selected suggestion that has a [preview](#previews) or whose description doesn't fit in its row. |
| `trigger` | string or string[] | `"ctrl+/"` | Manually trigger completions |

```toml
[keybindings]
accept = ["tab", "ctrl+y"]
accept_and_enter = "enter"
accept_common_prefix = "f2"
accept_word = "ctrl+arrow_right"
accept_ghost_text = "arrow_right"
dismiss = "escape"
navigate_up = ["arrow_up", "shift+tab"]
navigate_down = "arrow_down"
page_up = "page_up"
page_down = "page_down"
first = "home"
last = "end"
toggle_detail = "f1"
trigger = "ctrl+/"
```

Only `trigger` is active while the popup is closed, and `accept_ghost_text` and `accept_word` while there is ghost text, where they come before all others. Every other key goes to the shell untouched. While the popup is open, a key bound to several actions runs the first one in this order: `navigate_up`, `navigate_down`, `accept`, `accept_and_enter`, `dismiss`, `accept_common_prefix`, `accept_word`, `toggle_detail`, `page_up`, `page_down`, `first`, `last`. A key bound to none of them goes to the shell.

`ghost-complete doctor` warns about keys you bind that zsh uses too (shift+tab is commonly `reverse-menu-complete`, alt+. is `insert-last-word`), and about a key bound to two actions. The warnings are informational: zsh still gets the key whenever the popup doesn't take it.

#### Key Name Syntax

Key names are case-insensitive.

- Special keys: `tab`, `shift+tab`, `enter`, `escape`, `backspace`, `page_up`, `page_down`, `home`, `end`
- Function keys: `f1` through `f12`
- Arrow keys: `arrow_up`, `arrow_down`, `arrow_left`, `arrow_right`, each also with `ctrl+` or `alt+` (`ctrl+arrow_right`)
- Ctrl: `ctrl+a` through `ctrl+z`, `ctrl+space`, `ctrl+/`. Not available: `ctrl+c`, `ctrl+d`, `ctrl+z`, `ctrl+s`, `ctrl+q` (used by the terminal), `ctrl+i` and `ctrl+m` (the same as Tab and Enter).
- Alt: `alt+` followed by a letter, digit or ASCII punctuation (`alt+f`, `alt+.`), `alt+space`, `alt+enter`, `alt+backspace`. Not available: `alt+[`, `alt+]`, `alt+\`, `alt+^`, `alt+_`, which look like the start of a terminal escape sequence.

On macOS, Alt keys work only when the terminal sends Option as Alt (`macos-option-as-alt` in Ghostty, "Use Option as Meta key" in Terminal.app). Some terminals translate shortcuts before Ghost Complete sees them: Ghostty, for example, sends alt+left and alt+right as `alt+b` and `alt+f` by default.

Keys are recognised in their traditional encoding, which is what terminals send at a shell prompt. If a program switches the terminal to the kitty keyboard protocol, the protocol's own key codes are passed through and match no binding.

### `[theme]`

Customize popup colors and styles. Values are space-separated SGR token strings. An invalid style is a startup error: your shell starts without completions (see [Startup errors](#startup-errors)). Changes are applied live when config hot-reload is active.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `preset` | string | `""` | Base preset: a name from [Presets](#presets), or `auto` to [follow the terminal's background](#automatic-dark-and-light). Empty uses `dark`. Field overrides below take priority over preset values. |
| `auto_dark` | string | `""` | Preset that `auto` uses on a dark background. Empty uses `dark`. |
| `auto_light` | string | `""` | Preset that `auto` uses on a light background. Empty uses `light`. |
| `selected` | string | (from preset) | Style for the selected (highlighted) item |
| `description` | string | (from preset) | Style for suggestion descriptions |
| `match_highlight` | string | (from preset) | Style for fuzzy-matched characters |
| `item_text` | string | (from preset) | Style for non-selected item text |
| `scrollbar` | string | (from preset) | Style for the scrollbar track |
| `border` | string | (from preset) | Style for the popup border |
| `feedback_loading` | string | (from preset) | Style for Loading feedback |
| `feedback_empty` | string | (from preset) | Style for Empty feedback |
| `feedback_error` | string | (from preset) | Style for provider Error feedback |
| `git_modified` | string | (from preset) | Style for the description of a modified or deleted file |
| `git_staged` | string | (from preset) | Style for the description of a staged file |
| `git_untracked` | string | (from preset) | Style for the description of an untracked file |
| `git_conflicted` | string | (from preset) | Style for the description of a file with merge conflicts |
| `danger` | string | (from preset) | Style for the `!` that marks destructive suggestions such as `git push --force` |
| `ghost_text` | string | (from preset) | Style for the [ghost text](#ghost-text) after the cursor |

```toml
[theme]
preset = "catppuccin"
# Override individual fields from the preset:
match_highlight = "underline"
feedback_error = "dim fg:#d20f39"
```

#### Presets

| Preset | Selected | Description | Match Highlight | Item Text | Scrollbar | Border | Feedback Error | Danger |
|--------|----------|-------------|-----------------|-----------|-----------|--------|----------------|--------|
| `dark` | `reverse` | `dim` | `bold` | *(none)* | `dim` | `dim` | `dim fg:#f38ba8` | `bold fg:#f38ba8` |
| `light` | `fg:#1e1e2e bg:#dce0e8 bold` | `fg:#6c6f85` | `fg:#d20f39 bold` | *(none)* | `fg:#9ca0b0` | `fg:#9ca0b0` | `dim fg:#d20f39` | `bold fg:#d20f39` |
| `catppuccin` | `fg:#cdd6f4 bg:#585b70 bold` | `fg:#6c7086` | `fg:#f9e2af bold` | *(none)* | `fg:#585b70` | `fg:#585b70` | `dim fg:#f38ba8` | `bold fg:#f38ba8` |
| `material-darker` | `fg:#eeffff bg:#424242 bold` | `fg:#616161` | `fg:#ffcb6b bold` | *(none)* | `fg:#424242` | `fg:#424242` | `dim fg:#ff5370` | `bold fg:#ff5370` |
| `tokyonight` | `fg:#c0caf5 bg:#283457 bold` | `fg:#565f89` | `fg:#ff9e64 bold` | *(none)* | `fg:#3b4261` | `fg:#3b4261` | `dim fg:#f7768e` | `bold fg:#f7768e` |
| `gruvbox` | `fg:#ebdbb2 bg:#504945 bold` | `fg:#928374` | `fg:#fabd2f bold` | *(none)* | `fg:#665c54` | `fg:#665c54` | `dim fg:#fb4934` | `bold fg:#fb4934` |
| `nord` | `fg:#eceff4 bg:#434c5e bold` | `fg:#616e88` | `fg:#88c0d0 bold` | *(none)* | `fg:#4c566a` | `fg:#4c566a` | `dim fg:#bf616a` | `bold fg:#bf616a` |
| `rose-pine` | `fg:#e0def4 bg:#403d52 bold` | `fg:#6e6a86` | `fg:#f6c177 bold` | *(none)* | `fg:#524f67` | `fg:#524f67` | `dim fg:#eb6f92` | `bold fg:#eb6f92` |
| `dracula` | `fg:#f8f8f2 bg:#44475a bold` | `fg:#6272a4` | `fg:#f1fa8c bold` | *(none)* | `fg:#6272a4` | `fg:#6272a4` | `dim fg:#ff5555` | `bold fg:#ff5555` |
| `solarized` | `fg:#93a1a1 bg:#073642 bold` | `fg:#586e75` | `fg:#b58900 bold` | *(none)* | `fg:#586e75` | `fg:#586e75` | `dim fg:#dc322f` | `bold fg:#dc322f` |

| Preset | Git Modified | Git Staged | Git Untracked | Git Conflicted |
|--------|--------------|------------|---------------|----------------|
| `dark` | `fg:3` | `fg:2` | `fg:6` | `fg:1 bold` |
| `light` | `fg:#df8e1d` | `fg:#40a02b` | `fg:#179299` | `fg:#d20f39 bold` |
| `catppuccin` | `fg:#f9e2af` | `fg:#a6e3a1` | `fg:#94e2d5` | `fg:#f38ba8 bold` |
| `material-darker` | `fg:#ffcb6b` | `fg:#c3e88d` | `fg:#89ddff` | `fg:#ff5370 bold` |
| `tokyonight` | `fg:#e0af68` | `fg:#9ece6a` | `fg:#7dcfff` | `fg:#f7768e bold` |
| `gruvbox` | `fg:#fabd2f` | `fg:#b8bb26` | `fg:#83a598` | `fg:#fb4934 bold` |
| `nord` | `fg:#ebcb8b` | `fg:#a3be8c` | `fg:#88c0d0` | `fg:#bf616a bold` |
| `rose-pine` | `fg:#f6c177` | `fg:#9ccfd8` | `fg:#c4a7e7` | `fg:#eb6f92 bold` |
| `dracula` | `fg:#f1fa8c` | `fg:#50fa7b` | `fg:#8be9fd` | `fg:#ff5555 bold` |
| `solarized` | `fg:#b58900` | `fg:#859900` | `fg:#2aa198` | `fg:#dc322f bold` |

All presets leave `item_text` unstyled (default terminal foreground). `feedback_loading` and `feedback_empty` inherit `description` by default. Override `item_text` to colorize non-selected items.

The named palettes use the published colors of their dark variants (Tokyo Night "night", Gruvbox dark, Rosé Pine main, Solarized dark). `ghost-complete config edit` shows every preset in its own colors while a preset field is selected.

#### Automatic dark and light

```toml
[theme]
preset = "auto"
auto_dark = "tokyonight"
auto_light = "light"
```

With `preset = "auto"`, Ghost Complete asks the terminal for its background color (`OSC 11`) at startup and whenever the config changes, and uses `auto_dark` or `auto_light` to match. The question doesn't delay anything: until the answer arrives, or if the terminal never answers, `auto_dark` applies. Field overrides such as `selected` apply on both backgrounds.

Terminals that support color-scheme notifications (DECSET 2031) also tell Ghost Complete when their colors change, for example when macOS switches between light and dark. In other terminals, open a new shell or save the config to have the color checked again. An open popup keeps its colors until it is next redrawn.

Programs that ask the terminal for its colors or for these notifications themselves, such as Neovim, still get their answers.

#### `[theme.icons]`

Replaces single icons, whatever [`popup.icons`](#popup) is set to, except that `"none"` shows no icons at all. An icon can be up to two columns wide; `""` leaves it blank.

| Field | Suggestions | `"ascii"` icon |
|-------|-------------|----------------|
| `command` | Commands | `>` |
| `subcommand` | Subcommands | `+` |
| `flag` | Options | `-` |
| `file_path` | Files | `.` |
| `directory` | Directories | `/` |
| `git_branch` | Git branches | `*` |
| `git_tag` | Git tags | `#` |
| `git_remote` | Git remotes | `@` |
| `history` | History lines | `!` |
| `env_var` | Environment variables | `$` |
| `provider_value` | Values from providers and generators | `=` |
| `enum_value` | Fixed argument values | `:` |

```toml
[popup]
icons = "ascii"

[theme.icons]
git_branch = "\u2387"  # any character your font has
flag = ""
```

#### Style String Syntax

Styles are space-separated tokens:

| Token | Effect |
|-------|--------|
| `bold` | Bold text |
| `dim` | Dim/faint text |
| `underline` | Underlined text |
| `reverse` | Swap foreground/background |
| `fg:N` | Set foreground to 256-color index N (0-255) |
| `bg:N` | Set background to 256-color index N (0-255) |
| `fg:#RRGGBB` | Set foreground to 24-bit truecolor |
| `bg:#RRGGBB` | Set background to 24-bit truecolor |

Examples:
- `"reverse"` — inverted colors (default selected style)
- `"bold fg:255"` — bold white text
- `"dim"` — faint text (default description style)
- `"fg:#cdd6f4 bg:#585b70 bold"` — Catppuccin-style selection
- `"bold underline fg:208"` — bold underlined orange text

### `[experimental]`

Opt-in features that are not yet considered stable.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `multi_terminal` | bool | `false` | Enable unsupported/unknown terminals. All 10 supported terminals (Ghostty, Otty, Kitty, WezTerm, Alacritty, Rio, iTerm2, Terminal.app, Zed, VSCode) work without this flag. Set to `true` only if you want to try Ghost Complete on an unlisted terminal. |
| `aws_sdk_provider` | bool | `false` | Opt in to native AWS SDK completions. Default `false` means Ghost Complete does not make outbound AWS SDK calls. |
| `aws_sdk_fallback_to_cli` | bool | `true` | When native AWS SDK completions are enabled but cannot run, allow the existing `aws` CLI script path to produce slower fallback completions. |
| `brew_search_cap` | integer | `1000` | Ceiling on `brew search ""` results considered by the searchable-formulae provider. Lower this on slower machines; raise for broader unfiltered exploration. |

```toml
[experimental]
multi_terminal = true
aws_sdk_provider = false
aws_sdk_fallback_to_cli = true
brew_search_cap = 1000
```

`aws_sdk_provider` is intentionally default-off for the first AWS SDK release
because it can make HTTPS calls to AWS endpoints while completing AWS
arguments. Static completions and existing script-based AWS completions remain
available without enabling it.

`aws_sdk_fallback_to_cli` is independent. Keep it enabled if you have the AWS
CLI installed and want completions to continue when SDK credentials, profile
resolution, region configuration, or network access are unavailable. Set it to
`false` only if you prefer SDK-backed completions to fail closed instead of
shelling out to `aws`.

The AWS SDK provider uses the normal AWS credential/profile environment:
`AWS_ACCESS_KEY_ID` plus `AWS_SECRET_ACCESS_KEY`, optional
`AWS_SESSION_TOKEN`, `AWS_PROFILE` or `AWS_DEFAULT_PROFILE`, and
`AWS_REGION` or `AWS_DEFAULT_REGION`. It also reads profile names and regions
from `~/.aws/config` and `~/.aws/credentials`, or from `AWS_CONFIG_FILE` and
`AWS_SHARED_CREDENTIALS_FILE` when those are set. `ghost-complete doctor`
reports the visible AWS env/file state without making live AWS calls.

Ghost Complete auto-detects the terminal via `TERM_PROGRAM` and terminal-specific env vars (`KITTY_WINDOW_ID`, `WEZTERM_UNIX_SOCKET`, `ALACRITTY_SOCKET`, `ZED_TERM`, `VSCODE_IPC_HOOK_CLI`), then selects the appropriate rendering strategy:

- **Ghostty, Otty, Kitty, WezTerm, Rio, Zed** — DECSET 2026 synchronized output, native OSC 133 prompt markers. Otty is a Ghostty fork (`TERM_PROGRAM=otty`) and inherits Ghostty's exact capability profile; unlike Ghostty proper it does not set `GHOSTTY_RESOURCES_DIR`, so it is detected purely via `TERM_PROGRAM`.
- **VSCode** (and forks: VSCodium, Cursor, Windsurf, Positron, Trae) — DECSET 2026 synchronized output via xterm.js, native OSC 133. Coexists with VSCode's own shell integration: the proxy forwards the editor's OSC 633 sequences untouched so command decorations / sticky scroll / "run recent command" keep working, and while VSCode's integration is loaded, Ghost Complete's shell integration sends its prompt markers only to the proxy (OSC 7771), so the editor sees each prompt marked once.
- **Alacritty** — DECSET 2026 synchronized output, OSC 7771 shell integration prompt markers (Alacritty does not support OSC 133).
- **iTerm2 / Terminal.app** — pre-render buffer (single `write()` atomicity), OSC 7771 shell integration prompt markers. iTerm2's own shell integration keeps working next to it.

**tmux support:** Ghostty, Kitty, WezTerm, Alacritty, iTerm2, Zed, and VSCode are detected inside tmux via their respective env vars. Terminal.app inside tmux is not detected (it sets no env var that leaks through tmux).

## Logging

Ghost Complete logs through the `tracing` crate. Logging is configured via CLI flags and the `RUST_LOG` environment variable, not via `config.toml`.

### CLI Flags

| Flag | Default | Description |
|------|---------|-------------|
| `--log-level <level>` | `warn` | One of `trace`, `debug`, `info`, `warn`, `error`. Ignored when `RUST_LOG` is set. |
| `--log-file <path>` | (see below) | Write logs to this file. When unset in proxy mode, the default path is used. |

### Default Log File

In proxy mode (`ghost-complete` wrapping the shell), logs default to a file — never stderr — to avoid corrupting the terminal stream. The default path is:

```
$XDG_STATE_HOME/ghost-complete/ghost-complete.log
```

When `XDG_STATE_HOME` is unset, it falls back to:

```
~/.local/state/ghost-complete/ghost-complete.log
```

The parent directory is created automatically on startup. If directory creation fails, Ghost Complete prints a one-line warning to stderr and falls back to stderr logging for the duration of that run. If the log file itself can't be opened, it prints a one-line warning and runs without logging.

Subcommands (`status`, `doctor`, `crash-log`, `forget`, `spec`, `validate-specs`, `config`, `install`, `uninstall`) log to stderr by default; pass `--log-file` to redirect them.

### Level Hierarchy

```
error < warn < info < debug < trace
```

Setting `--log-level info` enables `info`, `warn`, and `error` events. `trace` is the most verbose and includes every internal decision point.

### `RUST_LOG` Precedence

`RUST_LOG` is read first and overrides `--log-level` when both are set. It uses the standard [`tracing-subscriber` `EnvFilter` syntax](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html), which supports per-crate, per-module, and per-span filters.

Examples:

```bash
# Everything at debug or higher
RUST_LOG=debug ghost-complete

# Debug only in the suggest engine; everything else at warn
RUST_LOG=warn,gc_suggest=debug ghost-complete

# Debug in the suggest engine and info in the PTY loop
RUST_LOG=gc_suggest=debug,gc_pty=info ghost-complete

# Trace a single module
RUST_LOG=gc_parser::osc=trace ghost-complete
```

Crate names use underscores (e.g. `gc_suggest`), not hyphens. Filter directives are comma-separated; the first bare level (if any) sets the global default.

### Tail-f Recipe

Open the log in a second terminal while reproducing an issue:

```bash
tail -f "${XDG_STATE_HOME:-$HOME/.local/state}/ghost-complete/ghost-complete.log"
```

### Generating a Bug Report

1. Start the proxy with verbose logging: `ghost-complete --log-level debug`.
2. Reproduce the bug in that session.
3. Attach `$XDG_STATE_HOME/ghost-complete/ghost-complete.log` (or the fallback path) to the GitHub issue.

If Ghost Complete crashed, attach the output of `ghost-complete crash-log` too.

For crate-targeted investigations, combine `--log-level` with `RUST_LOG`, e.g. `RUST_LOG=gc_pty=trace ghost-complete` to inspect the PTY loop in isolation.

### Crash Reports

A crash inside Ghost Complete doesn't take your shell with it:

- In the code behind the popup: the popup is removed and the session continues as a plain shell, without completions. Open a new tab to get them back.
- In a single completion source: only that source is turned off until you open a new tab.
- In the proxy itself: the terminal is restored and a plain shell takes over the tab, as after a [startup error](#startup-errors). What was running in the old shell is lost.

Each crash writes a report next to the log file, `$XDG_STATE_HOME/ghost-complete/crash-<time>-<pid>.log` (or under `~/.local/state`), readable only by you. The newest 10 are kept. `ghost-complete crash-log` prints the latest one, and `ghost-complete doctor` warns when it is less than 7 days old.

A report contains the version and commit, macOS and CPU architecture names, the terminal profile, the source location of the crash with a backtrace, and the time, level and source location of the last 32 log events. It leaves out the text of those events, and any crash message that could quote your command line. Nothing is sent anywhere.

## Latency Statistics

`ghost-complete status --latency` reports how fast Ghost Complete responded in recent sessions; add `--json` for scripts. It is shown instead of the spec status.

| Row | Measures |
|-----|----------|
| Keystroke to trigger | From reading the latest key to starting on suggestions. Includes `trigger.delay_ms` when the popup waited for a typing pause. |
| Suggest (sync) | Computing the suggestions that need no generator. |
| Keystroke to popup | From reading the latest key to writing the first popup for it. A popup overtaken by the next key isn't counted. |
| Written per render | Bytes sent to the terminal each time the popup is drawn. |
| Generators | Each run, slowest first by p95, with the number of timeouts and failures. Results from Ghost Complete's cache and runs cancelled by the next key aren't counted. All script generators share the row `script`, and those that run JavaScript share `js`. |

Percentiles come from histogram buckets and are accurate to about 6%.

Each session keeps its counts in memory and saves them every 5 minutes and when it ends, to a file of its own: `$XDG_STATE_HOME/ghost-complete/latency/<start time>-<pid>.json` (or under `~/.local/state`), readable only by you. The 20 most recently saved sessions are kept. The files hold how many events fell into each bucket and the generator names from the table above. They contain no commands, arguments or paths, and nothing is sent anywhere. Delete the directory to start over.

## Full Example

```toml
[trigger]
auto_chars = [' ', '/', '-']
delay_ms = 200

[popup]
max_visible = 8

[suggest]
max_results = 100
max_history_results = 3

[suggest.providers]
commands = true
filesystem = true
specs = true
git = false
js_runtime = true

[paths]
spec_dirs = ["~/.config/ghost-complete/specs"]

[keybindings]
accept = "tab"
accept_and_enter = "enter"
dismiss = "escape"
trigger = "ctrl+/"

[theme]
preset = "catppuccin"
match_highlight = "underline"
```

## Terminal-launched mode

By default, `ghost-complete install` starts Ghost Complete from your `.zshrc`: the shell your terminal opens replaces itself with Ghost Complete, which then starts your shell a second time. You can instead have the terminal start Ghost Complete directly. Your shell then:

- starts once per tab instead of twice;
- is a real login shell, so `.zprofile` and `.zlogin` run in the shell you type into;
- gets the terminal's own shell integration where the terminal provides one.

Keep the `ghost-complete install` setup in place. Inside Ghost Complete, the block in `.zshrc` sees it is already running, so it only loads the hooks that report prompts and the command line to Ghost Complete. It still starts Ghost Complete in tmux panes and in terminals you haven't configured.

Three rules apply to every terminal:

1. **Use the absolute path.** Apps started from the Dock or Spotlight don't get the `PATH` your shell sets up. Use the output of `command -v ghost-complete`, for example `/opt/homebrew/bin/ghost-complete`.
2. **Pass your shell and `-l`.** Ghost Complete runs its arguments as the shell. Without them it starts `$SHELL` as a non-login shell, and none of the terminals below make it a login shell for you.
3. **Turn on the terminal's own zsh integration explicitly.** Terminals that inject one decide from the name of the program they start, and `ghost-complete` isn't a shell they know. Ghostty has a setting for this; for the others, add the terminal's snippet below to `~/.zshrc` if you want its integration.

The examples use `/opt/homebrew/bin/ghost-complete` and `/bin/zsh`; use your own paths.

### Ghostty

In `~/.config/ghostty/config.ghostty` (or `~/.config/ghostty/config`):

```
command = /opt/homebrew/bin/ghost-complete /bin/zsh -l
shell-integration = zsh
```

`shell-integration = zsh` makes Ghostty inject its zsh integration although the command isn't `zsh`. On macOS Ghostty runs the command line through a shell; prefix it with `direct:` (Ghostty 1.2 or later) to have the arguments split on spaces without any shell parsing.

### Kitty

In `~/.config/kitty/kitty.conf`:

```
shell /opt/homebrew/bin/ghost-complete /bin/zsh -l
```

Kitty doesn't inject its shell integration into a program it doesn't recognise as a shell. To keep it, add Kitty's manual setup to `~/.zshrc` (Kitty's documentation also recommends `shell_integration disabled` in `kitty.conf` when you do):

```zsh
if test -n "$KITTY_INSTALLATION_DIR"; then
    export KITTY_SHELL_INTEGRATION="enabled"
    autoload -Uz -- "$KITTY_INSTALLATION_DIR"/shell-integration/zsh/kitty-integration
    kitty-integration
    unfunction kitty-integration
fi
```

### WezTerm

In `~/.wezterm.lua` (or `~/.config/wezterm/wezterm.lua`):

```lua
config.default_prog = { '/opt/homebrew/bin/ghost-complete', '/bin/zsh', '-l' }
```

On macOS, WezTerm's shell integration is always sourced from `~/.zshrc` by hand (`source /Applications/WezTerm.app/Contents/Resources/wezterm.sh`), so nothing changes.

### Alacritty

In `~/.config/alacritty/alacritty.toml` (Alacritty 0.14 or later; 0.13 calls the table `[shell]`):

```toml
[terminal.shell]
program = "/opt/homebrew/bin/ghost-complete"
args = ["/bin/zsh", "-l"]
```

Alacritty has no shell integration of its own.

### Rio

In `~/.config/rio/config.toml`:

```toml
[shell]
program = "/opt/homebrew/bin/ghost-complete"
args = ["/bin/zsh", "-l"]
```

Rio's own shell integration only reports the working directory, which Ghost Complete's hooks already do.

### iTerm2

In Settings → Profiles → General → Command, choose **Command** and enter:

```
/opt/homebrew/bin/ghost-complete /bin/zsh -l
```

**Custom Shell** drops the arguments, so it can't be used. iTerm2 doesn't load its shell integration automatically for a command; install it into `~/.zshrc` with iTerm2 → Install Shell Integration.

### Terminal.app

Terminal's "Shells open with" setting takes the path of a program, without arguments. Save this as an executable script, for example `~/.local/bin/ghost-complete-shell` (`chmod +x` it):

```sh
#!/bin/sh
exec /opt/homebrew/bin/ghost-complete /bin/zsh -l
```

Then choose Settings → General → Shells open with → **Command (complete path)** and enter the script's full path. Terminal's working-directory tracking comes from `/etc/zshrc` and keeps working.

### Zed

In `~/.config/zed/settings.json`:

```json
"terminal": {
  "shell": {
    "with_arguments": {
      "program": "/opt/homebrew/bin/ghost-complete",
      "args": ["/bin/zsh", "-l"]
    }
  }
}
```

Zed has no zsh integration of its own.

### VS Code

In `~/Library/Application Support/Code/User/settings.json`:

```jsonc
"terminal.integrated.profiles.osx": {
  "ghost-complete": {
    "path": "/opt/homebrew/bin/ghost-complete",
    "args": ["/bin/zsh", "-l"]
  }
},
"terminal.integrated.defaultProfile.osx": "ghost-complete",
"terminal.integrated.automationProfile.osx": { "path": "/bin/zsh" }
```

The automation profile keeps tasks and debug sessions out of Ghost Complete. VS Code injects its shell integration only when the profile's program is a shell, so add its manual setup to `~/.zshrc`:

```zsh
[[ "$TERM_PROGRAM" == "vscode" ]] && . "$(code --locate-shell-integration-path zsh)"
```

Forks such as Cursor use the same `terminal.integrated.*` settings in their own settings file. In the line above, use the fork's own command in place of `code` (for example `cursor` or `codium`). It has to be on your `PATH`, or the line fails at every shell start.

### If something goes wrong

If Ghost Complete can't start (see [Startup errors](#startup-errors)), it starts your shell in its place, without completions. In a terminal it doesn't support, it starts your shell directly. To go back to the default setup, remove the setting: the `.zshrc` block takes over again.

## Notes

- **Terminal shell integration:** Ghostty's and Kitty's own zsh integration (cursor shape, titles, `jump_to_prompt`, the sudo and ssh helpers) keeps working in the shell behind Ghost Complete. `init.zsh` hands it over before starting Ghost Complete, and while it is loaded Ghost Complete leaves marking prompts to the terminal.
- **Config hot-reload:** Some fields are applied live without restarting your shell. Others require a shell restart. See the table below.
- **Nerd Font icons:** The popup gutter uses Nerd Font icons. If your terminal font doesn't include Nerd Font patches, you'll see placeholder characters. Use a [Nerd Font](https://www.nerdfonts.com/), or set `[popup] icons = "ascii"`.
- **History control:** Use `max_history_results` (not `providers.history`) to control history. Set to `0` to disable history entirely.
- **Popup navigation:** PageUp, PageDown, Home, and End navigate the popup when it is visible and are forwarded to the shell when it is hidden. Rebind them with `page_up`, `page_down`, `first` and `last` in [`[keybindings]`](#keybindings).
- **Installed shell scripts:** `ghost-complete install` copies `init.zsh` and `ghost-complete.zsh` into `~/.config/ghost-complete/shell/`. At startup the proxy rewrites either file when it differs from the copy built into the binary, so the scripts always match the binary you run, and edits made to them directly are reverted. To keep your own version of a script, make that file a symlink; symlinked scripts are never rewritten.

### Startup errors

If the proxy can't start (a `config.toml` that doesn't parse, an invalid key name or style, an unsupported terminal), it prints the reason and starts your shell in its place, without completions. Run `ghost-complete doctor` to find the problem, fix it, and open a new tab. A broken edit picked up by hot-reload is different: it is rejected, and the running proxy keeps its previous config.

### Hot-Reload Behavior

| Section | Fields | Live Reload |
|---------|--------|:-----------:|
| `[theme]` | All fields | Yes |
| `[theme.icons]` | All fields | Yes |
| `[keybindings]` | All fields | Yes |
| `[trigger]` | `auto_chars` | Yes |
| `[trigger]` | `delay_ms` | No |
| `[trigger]` | `auto_trigger` | Yes |
| `[popup]` | `max_visible`, `borders`, `feedback_dismiss_ms`, `spinner`, `show_provider_errors`, `render_block_ms`, `min_width`, `max_width`, `description_box`, `description_box_max_width`, `description_box_lines`, `description_box_debounce_ms`, `preview`, `preview_lines`, `preview_files`, `preview_directories`, `preview_branches`, `tab_accepts_top`, `wrap_navigation`, `icons`, `ghost_text` | Yes |
| `[suggest]` | All fields | No |
| `[suggest.providers]` | All fields | No |
| `[suggest.ranking]` | All fields | No |
| `[suggest.spec_cache]` | All fields | No |
| `[history]` | `record` | Turning it off: yes. Turning it on: only if it was on when the shell started |
| `[history]` | `ignore` | Yes |
| `[paths]` | All fields | No |
| `[experimental]` | All fields | No |

Fields marked "No" require a shell restart (`source ~/.zshrc` or open a new terminal).
