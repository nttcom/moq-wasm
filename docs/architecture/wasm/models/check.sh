#!/usr/bin/env bash
# Checks every state the models of this directory can reach with tla-ts.
#
# Usage (Node on PATH):  docs/architecture/wasm/models/check.sh [file.tla.ts ...]
# A file is relative to this directory; the default is every model.
set -uo pipefail
cd "$(dirname "$0")"
[ $# -gt 0 ] || set -- *.tla.ts

failed=0
for model in "$@"; do
  echo "== $model"
  # More than one worker crashes tla 0.0.24 on playback_group.tla.ts.
  npx --yes tla@0.0.24 "$model" -workers 1 || failed=1
done
exit "$failed"
