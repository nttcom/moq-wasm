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

git fetch --quiet origin master

old_base=$(git rev-parse --verify "$1^{commit}")
shift
children=("$@")

for child in "${children[@]}"; do
  if ! git rev-parse --verify --quiet "$child^{commit}" >/dev/null; then
    echo "Unknown child branch: $child" >&2
    exit 1
  fi
done

print_push_commands() {
  local previous=master child
  echo "Run these commands yourself:"
  for child in "${children[@]}"; do
    echo "  git push --force-with-lease origin $child"
    echo "  gh pr edit $child --base $previous"
    previous=$child
  done
}

# The remaining rebases need the tips the branches had before this run.
print_remaining_rebases() {
  local index
  for ((index = $1 + 1; index < ${#children[@]}; index++)); do
    echo "  git rebase --onto ${children[index - 1]} ${old_tips[index - 1]} ${children[index]}"
  done
}

old_tips=()
for child in "${children[@]}"; do
  old_tips+=("$(git rev-parse --verify "$child^{commit}")")
done

position=0
new_base=$(git rev-parse --verify origin/master^{commit})
for child in "${children[@]}"; do
  if ! git merge-base --is-ancestor "$old_base" "$child"; then
    echo "Cannot restack $child: $old_base is not an ancestor of it." >&2
    exit 1
  fi
  if ! git rebase --onto "$new_base" "$old_base" "$child"; then
    if [[ -d "$(git rev-parse --git-path rebase-merge)" || -d "$(git rev-parse --git-path rebase-apply)" ]]; then
      echo "Conflict while rebasing $child onto $new_base." >&2
      {
        echo "Resolve it and run 'git rebase --continue'. Do not rerun this script; finish the stack with:"
        print_remaining_rebases "$position"
        print_push_commands
      } >&2
    else
      echo "Failed to rebase $child onto $new_base." >&2
    fi
    exit 1
  fi
  new_base=$(git rev-parse --verify "$child^{commit}")
  old_base=${old_tips[position]}
  position=$((position + 1))
done

echo "Restacked: ${children[*]}"
print_push_commands
