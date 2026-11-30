#!/usr/bin/env bash
# PostToolUse hook for Edit and Write: formats the file Claude just wrote with
# the formatter CI checks it with. Edits made through Bash are not seen here;
# the create-pull-request skill runs the full lint before pushing.
set -u

file=$(jq -r '.tool_input.file_path // empty')
[ -n "$file" ] && [ -f "$file" ] || exit 0

# A subagent may edit a file in another worktree, so use the file's own checkout.
root=$(git -C "$(dirname "$file")" rev-parse --show-toplevel 2>/dev/null) || exit 0
rel="${file#"$root"/}"

case "$rel" in
  *.rs)
    # rustfmt needs the crate's edition, which differs across the workspace.
    dir=$(dirname "$file")
    while [ "$dir" != "$root" ] && [ "$dir" != / ] && [ ! -f "$dir/Cargo.toml" ]; do dir=$(dirname "$dir"); done
    edition=$(sed -n 's/^edition *= *"\([0-9]*\)"/\1/p' "$dir/Cargo.toml" | head -n 1)
    rustfmt --edition "${edition:-2024}" "$file" >&2 || true
    ;;
  examples/browser/*.js | examples/browser/*.jsx | examples/browser/*.ts | examples/browser/*.tsx | \
  examples/browser/*.json | examples/browser/*.css | examples/browser/*.md | \
  sdk/js/js/*.js | sdk/js/js/*.ts | sdk/js/js/*.json | sdk/js/js/*.css | sdk/js/js/*.md)
    prettier="$root/node_modules/.bin/prettier"
    [ -x "$prettier" ] || prettier="$root/examples/browser/node_modules/.bin/prettier"
    [ -x "$prettier" ] || exit 0
    (cd "$root" && "$prettier" --write --log-level warn \
      --ignore-path .gitignore --ignore-path examples/browser/.prettierignore --ignore-path sdk/js/js/.prettierignore "$rel") >&2 || true
    ;;
  services/console/web/*.js | services/console/web/*.jsx | services/console/web/*.ts | services/console/web/*.tsx | \
  services/console/web/*.json | services/console/web/*.css | services/console/web/*.html | services/console/web/*.md)
    prettier="$root/services/console/web/node_modules/.bin/prettier"
    [ -x "$prettier" ] || exit 0
    (cd "$root/services/console/web" && "$prettier" --write --log-level warn "${rel#services/console/web/}") >&2 || true
    ;;
esac

exit 0
