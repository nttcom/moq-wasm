#!/usr/bin/env bash
# SessionStart hook: unlike bash, zsh aborts on an unmatched glob (`grep --include=*.rs`
# fails before it searches) and does not split unquoted variables into words.
set -u

[ -n "${CLAUDE_ENV_FILE:-}" ] || exit 0
echo 'if [ -n "${ZSH_VERSION:-}" ]; then setopt nonomatch sh_word_split; fi' >> "$CLAUDE_ENV_FILE"
