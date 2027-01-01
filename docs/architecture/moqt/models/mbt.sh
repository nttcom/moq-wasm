#!/usr/bin/env bash
# Model-based tests: for every instance module preceded by
# `// mbt: <test> [quint run option ...]`, generates random traces with
# `quint run --mbt` and replays them with the ignored test <test> of the
# cargo package <package> in docs/architecture/<package>/models (see README.md).
#
# Usage (Node and cargo on PATH):  docs/architecture/moqt/models/mbt.sh [file.qnt ...]
# A file is relative to this directory (../../relay/models/track.qnt); the default is every model of every package.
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
[ ${#files[@]} -eq 0 ] && files=(../../*/models/*.qnt)
echo "seed $SEED"
for file in "${files[@]}"; do
  [ -f "$file" ] || { echo "no model $file" >&2; exit 1; }
  package=$(basename "$(cd "$(dirname "$file")/.." && pwd)")
  while read -r main test options; do
    echo "== $main → $package $test"
    mkdir "$out/$main"
    [[ $options == *--max-steps* ]] || options+=" --max-steps 20"
    # An instance that expects a violation stops at its first one.
    [[ $options == *--no-invariant* ]] || options+=" --invariant safety"
    # shellcheck disable=SC2086 # the marker's options are separate words
    $QUINT run --main "$main" --mbt --seed "$SEED" \
      --n-traces "$TRACES" --max-samples "$TRACES" $options \
      --out-itf "$out/$main/trace_{seq}.itf.json" "$file" >/dev/null
    MODEL_TRACES="$out/$main" cargo test -p "$package" --lib "$test" -- --ignored --exact | tee "$out/$main.log"
    grep -q '^test result: ok. 1 passed' "$out/$main.log" || { echo "no test $test in $package" >&2; exit 1; }
  done < <(awk '/^\/\/ mbt: / { test = substr($0, 9) } /^module / && test { print $2, test; test = "" }' "$file")
done
