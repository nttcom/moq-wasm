#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"
source tests/compose-relays.sh

export RELAY_STDOUT_FILTER="${RELAY_STDOUT_FILTER:-relay=info,moqt=info}"
export RELAY_LOG_FILTER="${RELAY_LOG_FILTER:-relay=info,moqt=info}"
RESULT_LOG="$(mktemp)"

cleanup() {
  rm -f "$RESULT_LOG"
  stop_compose_relays
}
trap cleanup EXIT

start_compose_relays relay-a relay-b
RELAY_A_URL="$(node scripts/resolve-local-relay-url.mjs moqt://127.0.0.1:4433)"
RELAY_B_URL="$(node scripts/resolve-local-relay-url.mjs moqt://127.0.0.1:4434)"
echo "Using relay URLs: $RELAY_A_URL, $RELAY_B_URL"

run_suite() {
  if ! cargo run -p cascading-relay-e2e -- \
    --relay-a-url "$RELAY_A_URL" \
    --relay-b-url "$RELAY_B_URL" \
    --redis-url redis://localhost:6379 \
    --track-namespace anon/App/Channel/UserA \
    --track-name video "$@" 2>&1 | tee "$RESULT_LOG"; then
    exit 1
  fi

  if ! grep -q "cascading relay e2e passed" "$RESULT_LOG"; then
    echo "cascading relay e2e did not print passed marker" >&2
    exit 1
  fi
}

run_goaway_suite() {
  # Start the drain from a clean pair of relays: client sessions left over
  # from earlier scenarios would otherwise hold relay-a's drain open.
  docker compose up -d --wait --no-deps --force-recreate relay-a relay-b
  local relay_a_container
  relay_a_container="$(docker compose ps -q relay-a)"
  if [[ -z "$relay_a_container" ]]; then
    echo "relay-a container not found" >&2
    exit 1
  fi
  run_suite --scenario goaway --relay-a-container "$relay_a_container" "$@"
  # The drain stops relay-a; bring it back so later steps start clean.
  docker compose up -d --wait --no-deps --force-recreate relay-a
}

run_suite
run_goaway_suite

# The run above puts every hop, the inter-relay one included, on draft-18,
# so it also checks that Track Properties survive the cascade.
export RELAY_MOQT_VERSIONS=draft-14
docker compose up -d --wait --no-deps --force-recreate relay-a relay-b
run_suite --moqt-versions draft-14
run_goaway_suite --moqt-versions draft-14
