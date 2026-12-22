# Run by zsh_capture.rs with `zsh -f -c`. Gives a second zsh a pty, because
# completion functions only work in the line editor.
zmodload zsh/zpty || exit 1
zpty gc "${(q)_GC_ZSH} -f -i" || exit 1
zpty -w gc 'eval "$_GC_INNER"'
local out
zpty -r -m gc out $'*\1end\1*' || exit 1
# The pty turns \n into \r\n.
out=${out//$'\r'/}
out=${out#*$'\1begin\1'}
print -rn -- "${out%$'\1end\1'*}"
zpty -d gc
