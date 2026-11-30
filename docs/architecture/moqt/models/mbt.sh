#!/usr/bin/env bash
# Model-based test: generates random traces of new_group_requests_current
# with `quint run --mbt` and replays them on the code with the ignored test
# new_group_requests::model_based_tests (see README.md).
#
# Usage (Node and cargo on PATH):  docs/architecture/moqt/models/mbt.sh
# TRACES (default 500) sets the number of traces; SEED (default random) makes them reproducible.
# QUINT overrides the quint command (default: npx @informalsystems/quint@0.34.0).
set -euo pipefail
cd "$(dirname "$0")"
QUINT=${QUINT:-"npx --yes @informalsystems/quint@0.34.0"}
TRACES=${TRACES:-500}
SEED=${SEED:-$RANDOM}
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

echo "seed $SEED"
$QUINT run --main new_group_requests_current --invariant safety --mbt --seed "$SEED" \
  --n-traces "$TRACES" --max-samples "$TRACES" --max-steps 20 \
  --out-itf "$out/trace_{seq}.itf.json" new_group_requests.qnt >/dev/null
NEW_GROUP_REQUESTS_TRACES=$out cargo test -p moqt --lib new_group_requests::model_based_tests -- --ignored
