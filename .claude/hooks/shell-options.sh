#!/usr/bin/env bash
# SessionStart hook: zsh aborts a command whose glob matches nothing, so
# `grep --include=*.rs` fails before it searches and reads as "no results".
# Passes the glob through unchanged, as bash does.
set -u

[ -n "${CLAUDE_ENV_FILE:-}" ] || exit 0
echo 'if [ -n "${ZSH_VERSION:-}" ]; then setopt nonomatch; fi' >> "$CLAUDE_ENV_FILE"
