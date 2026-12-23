#!/usr/bin/env bash
# Restack child branches after their old parent was squash-merged to origin/master.
# Usage: restack.sh <old-parent-tip-or-branch> <child-branch>...
set -euo pipefail

if [[ $# -lt 2 ]]; then
  echo "Usage: $0 <old-parent-tip-or-branch> <child-branch>..." >&2
  exit 2
fi

if [[ -n "$(git status --porcelain)" ]]; then
  echo "Refusing to restack: the working tree is dirty. Commit or stash changes first." >&2
  exit 1
fi

if ! git rev-parse --verify --quiet origin/master >/dev/null; then
  echo "Refusing to restack: origin/master does not exist. Fetch it first." >&2
  exit 1
fi

old_base=$(git rev-parse --verify "$1^{commit}")
shift
children=("$@")

for child in "${children[@]}"; do
  if ! git rev-parse --verify --quiet "$child^{commit}" >/dev/null; then
    echo "Unknown child branch: $child" >&2
    exit 1
  fi
done

new_base=$(git rev-parse --verify origin/master^{commit})
for child in "${children[@]}"; do
  if ! git merge-base --is-ancestor "$old_base" "$child"; then
    echo "Cannot restack $child: $old_base is not an ancestor of it." >&2
    exit 1
  fi
  old_child=$(git rev-parse --verify "$child^{commit}")
  if ! git rebase --onto "$new_base" "$old_base" "$child"; then
    if [[ -d "$(git rev-parse --git-path rebase-merge)" || -d "$(git rev-parse --git-path rebase-apply)" ]]; then
      echo "Conflict while rebasing $child onto $new_base." >&2
      echo "Resolve it and run 'git rebase --continue' (or 'git rebase --abort'). Branches after $child were not rebased." >&2
    else
      echo "Failed to rebase $child onto $new_base." >&2
    fi
    exit 1
  fi
  new_base=$(git rev-parse --verify "$child^{commit}")
  old_base=$old_child
done

echo "Restacked: ${children[*]}"
echo "Run these commands yourself:"
previous=master
for child in "${children[@]}"; do
  echo "  git push --force-with-lease origin $child"
  echo "  gh pr edit $child --base $previous"
  previous=$child
done
