#!/usr/bin/env bash
# SessionStart hook: zsh aborts a command whose glob matches nothing, so
# `grep --include=*.rs` fails before it searches and reads as "no results",
# and keeps an unquoted variable as one word, unlike bash. Match bash: pass
# the glob through unchanged and split unquoted variables into words.
set -u

[ -n "${CLAUDE_ENV_FILE:-}" ] || exit 0
echo 'if [ -n "${ZSH_VERSION:-}" ]; then setopt nonomatch sh_word_split; fi' >> "$CLAUDE_ENV_FILE"
