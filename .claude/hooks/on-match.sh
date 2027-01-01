#!/bin/sh
# Usage: on-match.sh <hook> <word>...
# Runs the hook only when its input contains one of the words: starting Python on every Bash call slows all agents.
hook=$1
shift
input=$(cat)
for word; do
  case $input in
    *"$word"*)
      printf '%s' "$input" | "${0%/*}/$hook"
      exit
      ;;
  esac
done
