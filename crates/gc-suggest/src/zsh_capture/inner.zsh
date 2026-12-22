# Run by zsh_capture.rs in an interactive zsh without startup files. The
# markers are made of control characters: the pty echoes this script's name,
# not its content.
_gc_command=$_GC_COMMAND _gc_line=$_GC_LINE _gc_dump=$_GC_DUMP
[[ -n $_GC_CAPTURE_FPATH ]] && fpath=(${(s.:.)_GC_CAPTURE_FPATH})
_gc_fpath_checked=$_GC_CAPTURE_FPATH
# Completion functions run programs, which shouldn't see these.
unset _GC_COMMAND _GC_LINE _GC_DUMP _GC_CAPTURE_FPATH _GC_ZSH _GC_INNER
unset HISTFILE zle_bracketed_paste
PROMPT= RPROMPT= PS2= COLUMNS=500 LINES=100

_gc_end() {
  print -n -- $'\1end\1'
  exit 0
}

autoload -Uz compinit
# With -C, compinit doesn't look for directories that others can write to. The
# fpath of the user's shell has been through that, zsh's own hasn't.
if [[ -n $_gc_fpath_checked ]]; then
  compinit -C -d "$_gc_dump"
else
  compinit -i -d "$_gc_dump"
fi
if (( ! ${+_comps[$_gc_command]} )); then
  print -n -- $'\1begin\1'
  _gc_end
fi

zstyle ':completion:*' matcher-list ''
zstyle ':completion:*' completer _complete
zstyle ':completion:*' list-grouped false
zstyle ':completion:*' list-separator ''
zstyle ':completion:*' insert-tab false
zstyle ':completion:*' verbose yes

# We list files ourselves.
_files() { return 1 }
_path_files() { return 1 }
_directories() { return 1 }

# Some functions have a program evaluate a project's files, which may come from
# somebody else. That's fine on Tab, but not while the user is still typing. We
# run in /, where there is no project. These are for one given by its path.
for _gc_name in _aap _ansible _ant _composer _django _gradle _make _quilt \
    _rake _scons _vagrant; do
  functions[$_gc_name]='return 1'
done
# Completes the command of the line, and also the one after `eval` or `nice`.
# Leave that one out: the engine only knows about the first.
autoload +X -Uz _normal
functions[_gc_normal]=$functions[_normal]
_gc_depth=0
_normal() {
  (( _gc_depth++ )) && return 1
  _gc_normal "$@"
}

# Print the matches instead of adding them to zsh's list.
compadd() {
  # Only fills an array for the calling function.
  if (( ${@[1,(i)(-|--)][(I)-*[OAD]]} )); then
    builtin compadd "$@"
    return
  fi
  local -a _gc_hits _gc_listed _gc_names
  local _gc_from
  if (( $@[(I)-*d] )); then
    _gc_from=${@[$(( ${@[(i)-*d]} + 1 ))]}
    if [[ $_gc_from == \(*\) ]]; then
      _gc_listed=("${(@Q)${(z)_gc_from[2,-2]}}")
    else
      _gc_listed=("${(@P)_gc_from}")
    fi
  fi
  builtin compadd -A _gc_hits -D _gc_listed "$@"
  local _gc_status=$?
  setopt localoptions norcexpandparam extendedglob
  local -A _gc_P _gc_p _gc_S _gc_s
  zparseopts -E P:=_gc_P p:=_gc_p S:=_gc_S s:=_gc_s
  local _gc_i
  for (( _gc_i = 1; _gc_i <= $#_gc_hits; _gc_i++ )); do
    print -rn -- $'\1'"$IPREFIX$_gc_P$_gc_p$_gc_hits[_gc_i]$_gc_s$_gc_S"$'\2'"$_gc_listed[_gc_i]"$'\3'
  done
  return $_gc_status
}

_gc_begin() { print -n -- $'\1begin\1' }
compprefuncs=(_gc_begin)
comppostfuncs=(_gc_end)

zle-line-init() {
  BUFFER=$_gc_line CURSOR=$#_gc_line
  zle complete-word
  _gc_end
}
zle -N zle-line-init
