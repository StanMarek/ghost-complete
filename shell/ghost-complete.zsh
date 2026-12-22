# Ghost Complete — Zsh integration
# init.zsh loads this file at the first prompt of a shell running behind the
# proxy; there is no need to source it from .zshrc. It is sourced inside a
# function, so a top-level `typeset` needs -g to stay global.
#
# Provides prompt boundary markers so the proxy can detect prompt
# boundaries and track the current command buffer.
# OSC 133: semantic prompts, for terminals that parse them (Ghostty, kitty,
#   WezTerm, ...). Not sent when the terminal's own zsh integration is loaded.
# OSC 7771: Ghost Complete's private prompt boundary, stripped by the proxy
# OSC 7775: the command that ran and its exit status, stripped by the proxy
# OSC 7: current working directory reporting

# Percent-encode a path for use in file:// URIs (RFC 8089).
# Strict alphabet: only [a-zA-Z0-9._~/-] passes through. ';' MUST be
# encoded because vte splits OSC params on it (see ADR 0003).
_gc_urlencode_path() {
    local input="$1" encoded="" i ch hex
    local LC_ALL=C  # force byte-level iteration for correct UTF-8 encoding
    for (( i = 1; i <= ${#input}; i++ )); do
        ch="${input[$i]}"
        case "$ch" in
            [a-zA-Z0-9._~/-])
                encoded+="$ch"
                ;;
            *)
                printf -v hex '%%%02X' "'$ch"
                encoded+="$hex"
                ;;
        esac
    done
    printf '%s' "$encoded"
}

# Percent-encode a command-line buffer for OSC 7772 transport.
#
# Strict alphabet for OSC 7772 transport: [a-zA-Z0-9._~/-] plus literal
# space. Differs from _gc_urlencode_path only by allowing space (path
# components rarely need a literal space and percent-encoding is harmless
# if they do). Everything else — including ';', '%', '\', all control
# bytes (0x00-0x1F, 0x7F) and high bytes (0x80-0xFF) — gets `%XX`-encoded.
# This is non-negotiable: any unencoded ';' would split the OSC parameter
# list and silently truncate the buffer at the parser; any unencoded BEL
# (0x07) or ESC+ST (0x1B 0x5C) would terminate the OSC envelope mid-
# payload; an unencoded ESC could smuggle a nested escape sequence into
# the parser's state machine. See ADR 0003.
#
# Do NOT widen the allow-list. If a future use case wants more characters
# unencoded, weigh it against the cost of re-introducing the original
# truncation/smuggling bug class and reject it anyway.
_gc_urlencode_buffer() {
    local input="$1" encoded="" i ch hex
    local LC_ALL=C  # byte-level iteration so multi-byte UTF-8 round-trips
    for (( i = 1; i <= ${#input}; i++ )); do
        ch="${input[$i]}"
        case "$ch" in
            ' '|[a-zA-Z0-9._~/-])
                encoded+="$ch"
                ;;
            *)
                printf -v hex '%%%02X' "'$ch"
                encoded+="$hex"
                ;;
        esac
    done
    printf '%s' "$encoded"
}

# Shell-side budgets. Below the Rust hard cap (1 MiB) so we never produce
# a frame the parser will reject silently. Per-entry cap drops individual
# pathological values (e.g. a multi-MB LS_COLORS) without losing the rest.
typeset -gi _GC_ENV_TOTAL_BUDGET=524288
typeset -gi _GC_ENV_PER_VALUE_CAP=16384

_gc_report_env() {
    # Before anything that expands the secret: `set -x` would print it.
    setopt localoptions noxtrace
    # The proxy ignores reports without the secret (ADR 0010).
    [[ -n "$GHOST_COMPLETE_ACTIVE" && -n ${_GC_NONCE-} ]] || return

    local key meta value encoded entry payload="" truncated=0
    local -i used=0

    # High-priority groups first so credentials/PATH survive a tight budget.
    local -a essentials=(PATH HOME USER SHELL PWD OLDPWD LANG TERM \
        GHOSTTY_RESOURCES_DIR KITTY_WINDOW_ID WEZTERM_UNIX_SOCKET \
        ALACRITTY_SOCKET ZED_TERM VSCODE_INJECTION ITERM_SESSION_ID)
    local -a auth_prefixes=(AWS_ GITHUB_ GH_ GOOGLE_ DOCKER_ KUBECONFIG \
        SSH_AUTH_SOCK XDG_)

    _gc_env_emit() {
        local k="$1"
        # Skip GC-internal vars so we never leak our own state.
        case "$k" in
            GHOST_COMPLETE_*|_GC_*) return ;;
        esac
        [[ -n "$k" && "$k" != [0-9]* && "$k" != *[^a-zA-Z0-9_]* ]] || return
        meta="${parameters[$k]}"
        [[ "$meta" == *scalar* && "$meta" == *export* ]] || return
        value="${(P)k}"
        entry="$(_gc_urlencode_buffer "${k}=${value}")"
        if (( ${#entry} > _GC_ENV_PER_VALUE_CAP )); then
            truncated=1
            return
        fi
        if (( used + ${#entry} + 3 > _GC_ENV_TOTAL_BUDGET )); then
            truncated=1
            return
        fi
        payload+="${entry}%00"
        (( used += ${#entry} + 3 ))
    }

    local k_seen=""
    for key in "${essentials[@]}"; do
        _gc_env_emit "$key"
        k_seen+="|$key|"
    done
    local prefix
    for key in ${(ok)parameters[(R)*export*]}; do
        for prefix in "${auth_prefixes[@]}"; do
            [[ "$key" == ${prefix}* ]] || continue
            [[ "$k_seen" == *"|$key|"* ]] && continue
            _gc_env_emit "$key"
            k_seen+="|$key|"
        done
    done
    for key in ${(ok)parameters[(R)*export*]}; do
        [[ "$k_seen" == *"|$key|"* ]] && continue
        _gc_env_emit "$key"
    done

    # Where the user's completion functions are. Not before compinit, which
    # leaves out directories that others can write to.
    if (( ${+functions[compdef]} )); then
        entry=$(_gc_urlencode_buffer "_GC_FPATH=${(j.:.)fpath}")
        if (( ${#entry} <= _GC_ENV_PER_VALUE_CAP && used + ${#entry} + 3 <= _GC_ENV_TOTAL_BUDGET )); then
            payload+="${entry}%00"
            (( used += ${#entry} + 3 ))
        fi
    fi

    unset -f _gc_env_emit

    if [[ "$payload" == "${_GC_LAST_ENV_PAYLOAD-}" ]]; then
        return
    fi
    typeset -g _GC_LAST_ENV_PAYLOAD="$payload"
    printf '\e]7773;%s;%s\a' "$_GC_NONCE" "$payload"

    # Truncation diagnostic on OSC 7774. One-shot via _GC_ENV_TRUNCATED_REPORTED.
    if (( truncated )) && [[ -z "${_GC_ENV_TRUNCATED_REPORTED-}" ]]; then
        typeset -g _GC_ENV_TRUNCATED_REPORTED=1
        printf '\e]7774;env_truncated;%d\a' "$used"
    fi
}

# True when the host terminal natively parses OSC 133 for its own prompt
# tracking (or emits its own proprietary markers on top, like VSCode's
# OSC 633). In those terminals our OSC 7771 fallback is redundant — the
# terminal already understands the OSC 133 we emit below, and OSC 7771
# only exists for terminals that mangle OSC 133. Currently covers
# Ghostty, Otty (a Ghostty fork), Kitty, WezTerm, Rio, Zed, and VSCode
# (the latter only once its shell integration is active, signalled by
# VSCODE_INJECTION being set).
_gc_native_osc133() {
    [[ "$TERM_PROGRAM" == "ghostty" || -n "$GHOSTTY_RESOURCES_DIR" ]] && return 0
    # Otty is a Ghostty fork; it parses OSC 133 natively like Ghostty.
    [[ "$TERM_PROGRAM" == "otty" ]] && return 0
    [[ -n "$KITTY_WINDOW_ID" ]] && return 0
    [[ -n "$WEZTERM_UNIX_SOCKET" || "$TERM_PROGRAM" == "WezTerm" ]] && return 0
    [[ "$TERM_PROGRAM" == "rio" ]] && return 0
    [[ -n "$ZED_TERM" ]] && return 0
    [[ -n "$VSCODE_INJECTION" ]] && return 0
    return 1
}

# True when the terminal's own zsh integration is loaded in this shell
# (Ghostty, kitty, iTerm2, VS Code; init.zsh re-arms it for the shell behind
# the proxy, or .zshrc loads it). The terminal then marks prompts itself, with
# OSC 133 or, in VS Code, OSC 633. Ours would mark each prompt twice, and where
# the terminal's precmd hook runs last (Ghostty, kitty) our 133;A would come
# ahead of its 133;D for the previous command. Leave the terminal's stream
# alone and give the proxy our marks on the private OSC 7771, which it strips
# from the output.
_gc_terminal_marks_prompts() {
    (( ${+functions[_ghostty_precmd]} || ${+functions[_ghostty_deferred_init]} \
        || ${+functions[_ksi_precmd]} || ${+functions[_ksi_deferred_init]} \
        || ${+functions[iterm2_precmd]} || ${+functions[__vsc_precmd]} ))
}

# init.zsh has done this already, unless .zshrc sources only this file.
() {
    setopt localoptions noxtrace
    [[ -n ${GHOST_COMPLETE_NONCE-} ]] || return 0
    typeset -g _GC_NONCE=$GHOST_COMPLETE_NONCE
    typeset -g +x _GC_NONCE
    unset GHOST_COMPLETE_NONCE
}

# Longer lines, typically pasted scripts, are not reported.
typeset -gi _GC_COMMAND_MAX=4096

# Tell the proxy which command starts, unless zsh itself wouldn't keep it in
# its history. $1 is the line as typed, empty if zsh keeps no history; $2 has
# aliases expanded. See ADR 0010.
_gc_report_command_start() {
    setopt localoptions noxtrace extendedglob
    [[ -n ${_GC_NONCE-} ]] || return
    # `exec zsh` replaces this shell, and the new one needs the secret.
    # _gc_report_command_end takes it back if this shell is still there.
    [[ $2 == [[:space:]]#exec[[:space:]]* ]] && export GHOST_COMPLETE_NONCE=$_GC_NONCE

    [[ -n $1 && -n ${HISTFILE-} && ${SAVEHIST:-0} -gt 0 ]] || return
    (( ${#1} <= _GC_COMMAND_MAX )) || return
    # A leading space hides a line whether or not HIST_IGNORE_SPACE is set.
    [[ $1 == [[:space:]]* ]] && return
    [[ ${aliases[${1%%[[:space:]]*}]-} == [[:space:]]* ]] && return
    [[ -n ${HISTORY_IGNORE-} && $1 == ${~HISTORY_IGNORE} ]] && return

    typeset -g _GC_COMMAND_REPORTED=1
    printf '\e]7775;%s;start;%s\a' "$_GC_NONCE" "$(_gc_urlencode_buffer "$1")"
}

# $1 is the exit status.
_gc_report_command_end() {
    setopt localoptions noxtrace
    [[ -n ${_GC_NONCE-} ]] || return
    unset GHOST_COMPLETE_NONCE
    [[ -n ${_GC_COMMAND_REPORTED-} ]] || return
    unset _GC_COMMAND_REPORTED
    printf '\e]7775;%s;end;%d\a' "$_GC_NONCE" "$1"
}

_gc_precmd() {
    _gc_report_command_end $?
    # Mark: prompt is about to be displayed
    if _gc_terminal_marks_prompts; then
        # Only the proxy needs it, and only the proxy strips it.
        if [[ -n "$GHOST_COMPLETE_ACTIVE" ]]; then printf '\e]7771;A\a'; fi
    else
        printf '\e]133;A\a'
        _gc_native_osc133 || printf '\e]7771;A\a'
    fi
    _gc_report_env
}

_gc_preexec() {
    _gc_report_command_start "$1" "$3"
    # Mark: command is about to execute
    if _gc_terminal_marks_prompts; then
        # Only the proxy needs it, and only the proxy strips it.
        if [[ -n "$GHOST_COMPLETE_ACTIVE" ]]; then printf '\e]7771;C\a'; fi
    else
        printf '\e]133;C\a'
        _gc_native_osc133 || printf '\e]7771;C\a'
    fi
}

# Use add-zsh-hook (which dedups) rather than `precmd_functions+=(…)` /
# `chpwd_functions+=(…)` which append unconditionally and grow the hook
# list every time the file is re-sourced.
autoload -Uz add-zsh-hook
add-zsh-hook precmd _gc_precmd
add-zsh-hook preexec _gc_preexec

# Report current working directory via OSC 7 on directory change and at every
# prompt. The proxy uses it for filesystem completions and follows it with a
# real chdir so multiplexers open new panes here (#172). The per-prompt report
# matters because zsh runs chpwd inside subshells: `( cd /tmp )` reports a
# directory this shell never entered. The encoding is cached per $PWD so the
# prompt path stays fork-free; a subshell only updates its own copy.
typeset -g _GC_OSC7_PWD _GC_OSC7_ENCODED
_gc_osc7() {
    if [[ "$PWD" != "$_GC_OSC7_PWD" ]]; then
        _GC_OSC7_PWD="$PWD"
        _GC_OSC7_ENCODED="$(_gc_urlencode_path "$PWD")"
    fi
    printf '\e]7;file://%s%s\a' "$HOST" "$_GC_OSC7_ENCODED"
}

add-zsh-hook chpwd _gc_osc7
add-zsh-hook precmd _gc_osc7

# Report current command buffer to the proxy via OSC 7772 (secure framing).
# Fires after every buffer modification (typing, deletion, cursor movement, paste).
#
# Do NOT inline `$BUFFER` raw into the OSC payload. See ADR 0003.
# Raw bytes corrupt the OSC envelope when `$BUFFER` contains `;`, `\a`,
# or `\e`: vte splits OSC params on `;`, BEL terminates the envelope, and
# embedded `\e]…\a` smuggles a nested OSC into the parser's state machine.
#
# The legacy OSC 7770 emission is gone. The parser still accepts 7770
# during the deprecation window but logs a one-shot warn! to nudge the
# user (or distro packager) towards a fresh shell integration.
#
# The secret (ADR 0010) tells the proxy that the line is not forged. Without
# it, there is no ghost text.
_gc_report_buffer() {
    setopt localoptions noxtrace
    [[ -n "$GHOST_COMPLETE_ACTIVE" ]] || return
    local encoded
    encoded="$(_gc_urlencode_buffer "$BUFFER")"
    printf '\e]7772;%d;%s;%s\a' "$CURSOR" "$encoded" "${_GC_NONCE-}"
}

# Chain into the existing zle-line-pre-redraw widget without using
# add-zle-hook-widget: its dispatcher renames $WIDGET to
# `azhw:zle-line-pre-redraw`, breaking frameworks (z4h, p10k) that key
# behavior off $WIDGET inside the hook (e.g., z4h's _zsh_highlight()
# guard for the post-Enter prompt render).
_gc_install_zle_hook() {
    # Idempotent: skip if our wrapper or the direct-install fallback is
    # already in place. The two exact strings correspond to the two
    # install branches below — anything else falls through to re-evaluate.
    local current="${widgets[zle-line-pre-redraw]:-}"
    if [[ "$current" == "user:_gc_zle_line_pre_redraw" || "$current" == "user:_gc_report_buffer" ]]; then
        return
    fi
    # Three-way dispatch:
    #   1. No widget registered         → direct-install _gc_report_buffer.
    #   2. Existing plain user widget   → chain over it so $WIDGET is preserved.
    #   3. Existing non-user widget
    #      (completion:/builtin:/…)     → don't clobber it; emit OSC 7774
    #      zle_hook_disabled (only when $GHOST_COMPLETE_ACTIVE is set, so
    #      we don't leak the frame to a bare terminal) so the proxy can
    #      warn. We can't chain a non-user widget safely, and silently
    #      clobbering someone else's registration is worse than losing
    #      our buffer hook.
    if (( ! ${+widgets[zle-line-pre-redraw]} )); then
        zle -N zle-line-pre-redraw _gc_report_buffer
    elif [[ "${widgets[zle-line-pre-redraw]}" == user:* ]]; then
        local existing="${widgets[zle-line-pre-redraw]}"
        zle -N _gc_orig_zle_line_pre_redraw "${existing#user:}"
        _gc_zle_line_pre_redraw() {
            _gc_report_buffer
            zle _gc_orig_zle_line_pre_redraw -- "$@"
        }
        zle -N zle-line-pre-redraw _gc_zle_line_pre_redraw
    else
        # Non-user widget: chaining is unsafe. Don't clobber, but record a
        # diagnostic so the proxy can surface a clear warning. The 7774
        # emission is gated on $GHOST_COMPLETE_ACTIVE so we don't leak the
        # frame to a bare terminal when the proxy isn't watching.
        local descriptor="${widgets[zle-line-pre-redraw]}"
        local encoded_desc
        encoded_desc="$(_gc_urlencode_buffer "$descriptor")"
        if [[ -n "$GHOST_COMPLETE_ACTIVE" ]]; then
            printf '\e]7774;zle_hook_disabled;%s\a' "$encoded_desc"
        fi
    fi
}

_gc_install_zle_hook
unset -f _gc_install_zle_hook
