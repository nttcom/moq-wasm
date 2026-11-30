#!/usr/bin/env bash
# Model-based tests: for every instance module preceded by
# `// mbt: <test>`, generates random traces with `quint run --mbt` and
# replays them with the ignored moqt test <test> (see README.md).
#
# Usage (Node and cargo on PATH):  docs/architecture/moqt/models/mbt.sh [file.qnt ...]
# TRACES (default 500) sets the number of traces per instance; SEED (default random) makes them reproducible.
# QUINT overrides the quint command (default: npx @informalsystems/quint@0.34.0).
set -euo pipefail
cd "$(dirname "$0")"
QUINT=${QUINT:-"npx --yes @informalsystems/quint@0.34.0"}
TRACES=${TRACES:-500}
SEED=${SEED:-$RANDOM}
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

files=("$@")
[ ${#files[@]} -eq 0 ] && files=(*.qnt)
echo "seed $SEED"
for file in "${files[@]}"; do
  while read -r main test; do
    echo "== $main → $test"
    mkdir "$out/$main"
    $QUINT run --main "$main" --invariant safety --mbt --seed "$SEED" \
      --n-traces "$TRACES" --max-samples "$TRACES" --max-steps 20 \
      --out-itf "$out/$main/trace_{seq}.itf.json" "$file" >/dev/null
    MODEL_TRACES="$out/$main" cargo test -p moqt --lib "$test" -- --ignored --exact
  done < <(awk '/^\/\/ mbt: / { test = $3 } /^module / && test { print $2, test; test = "" }' "$file")
done
