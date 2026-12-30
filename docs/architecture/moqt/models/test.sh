#!/usr/bin/env bash
# Runs the deterministic Quint tests (`run ...Test`) of every module that
# defines them, in every model of every package.
#
# Usage (Node on PATH):  docs/architecture/moqt/models/test.sh [file.qnt ...]
# A file is relative to this directory (../../relay/models/track.qnt); the default is every model of every package.
# QUINT overrides the quint command (default: npx @informalsystems/quint@0.34.0).
set -euo pipefail
cd "$(dirname "$0")"
QUINT=${QUINT:-"npx --yes @informalsystems/quint@0.34.0"}

files=("$@")
[ ${#files[@]} -eq 0 ] && files=(../../*/models/*.qnt)
failed=0
for file in "${files[@]}"; do
  [ -f "$file" ] || { echo "no model $file" >&2; exit 1; }
  while read -r main; do
    echo "== $main"
    if ! $QUINT test --backend typescript --main "$main" "$file"; then failed=1; fi
  done < <(awk '
    /^\/\/ expect: / { expect = $3; next }
    /^module / {
      mod = $2
      mods[++n] = mod
      expect_of[mod] = expect
      expect = ""
      next
    }
    /^[[:space:]]*const / { has_const[mod] = 1; next }
    /^[[:space:]]*run[[:space:]]+[A-Za-z0-9_]*Test([[:space:]]*\([^)]*\))?[[:space:]]*=/ { has_tests[mod] = 1; next }
    /^[[:space:]]*import[[:space:]]+[A-Za-z0-9_]+[[:space:]]*\(/ {
      imported = $2
      sub(/\(.*/, "", imported)
      imports[mod] = imported
      next
    }
    END {
      for (i = 1; i <= n; i++) {
        m = mods[i]
        if (!has_tests[m]) continue
        if (!has_const[m]) { print m; continue }
        # A parameterized model runs its tests through an instance.
        for (j = 1; j <= n; j++) {
          if (imports[mods[j]] == m && expect_of[mods[j]] == "ok") print mods[j]
        }
      }
    }
  ' "$file")
done
exit $failed
