#!/usr/bin/env bash
# Old releases against the relay of this checkout. The old side runs the test
# program of its own tag, because HEAD's tests assert fixes it does not have.
#
# 1. Released SDKs: the cross-version-e2e client of the newest js-sdk-v*,
#    python-sdk-v* and rust-sdk-v* tag, against relay-a of the compose stack.
#    This covers the `moqt` crate each SDK ships, not their TypeScript and
#    Python layers.
# 2. The previous relay (the newest services-v* tag, or
#    COMPAT_PREVIOUS_RELAY_REF): the cascading-relay-e2e client of that commit,
#    GOAWAY scenario included, with relay-a new and relay-b old, then swapped.
set -euo pipefail

# Release tags known not to work with this checkout, space-separated. Only the
# newest tag of a prefix is tested, so an entry stops mattering at its next release.
BROKEN_TAGS=""

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"
source tests/compose-relays.sh

OLD_TARGET_DIR="$ROOT_DIR/target/compat"
WORK_DIR="$(mktemp -d)"

cleanup() {
  stop_compose_relays
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

newest_tag() {
  git for-each-ref --count=1 --sort=-v:refname --format='%(refname:short)' "refs/tags/$1*"
}

is_listed_broken() {
  [[ " $BROKEN_TAGS " == *" $1 "* ]] || return 1
  echo "skipping $1: listed in BROKEN_TAGS"
}

# Builds package `$2` of commit `$1` to $OLD_TARGET_DIR/debug/$2.
build_old() {
  local commit="$1" package="$2" source_dir="$WORK_DIR/$1"
  mkdir -p "$source_dir"
  # -m gives the files the current time: cargo compares it to reuse a build, and
  # the commit's time would make another commit's build in the directory look fresh.
  git archive "$commit" | tar -x -m -C "$source_dir"
  (cd "$source_dir" && CARGO_TARGET_DIR="$OLD_TARGET_DIR" cargo build --locked -p "$package")
}

echo "=== released SDKs against the new relay ==="
start_compose_relays relay-a relay-b
relay_a_url="$(node scripts/resolve-local-relay-url.mjs moqt://127.0.0.1:4433)"
relay_b_url="$(node scripts/resolve-local-relay-url.mjs moqt://127.0.0.1:4434)"

tested_trees=""
for prefix in js-sdk-v python-sdk-v rust-sdk-v; do
  tag="$(newest_tag "$prefix")"
  if [[ -z "$tag" ]]; then
    echo "no $prefix* tag in this repository: fetch the tags" >&2
    exit 1
  fi
  if is_listed_broken "$tag"; then
    continue
  fi
  trees="$(git rev-parse "$tag:crates/moqt" "$tag:tests/cross-version-e2e" "$tag:tests/e2e-client" | tr '\n' '-')"
  if [[ "$tested_trees" == *"$trees"* ]]; then
    echo "$tag: same moqt and test client as a tag above"
    continue
  fi
  tested_trees+=" $trees"
  echo "--- $tag ---"
  build_old "$(git rev-parse "$tag^{commit}")" cross-version-e2e
  MOQT_E2E_RELAY_URL="$relay_a_url" "$OLD_TARGET_DIR/debug/cross-version-e2e"
done

echo "=== previous relay and new relay in one cluster ==="
previous="${COMPAT_PREVIOUS_RELAY_REF:-}"
if [[ -z "$previous" ]]; then
  previous="$(newest_tag services-v)"
  if [[ -z "$previous" ]]; then
    echo "skipped the previous relay: no services-v* tag and no COMPAT_PREVIOUS_RELAY_REF"
    exit 0
  fi
  if is_listed_broken "$previous"; then
    exit 0
  fi
fi
commit="$(git rev-parse --verify "$previous^{commit}")"
old_relay_image="ghcr.io/nttcom/moq-wasm/relay:$commit"
echo "previous relay: $previous ($old_relay_image)"
build_old "$commit" cascading-relay-e2e

run_old_client() {
  "$OLD_TARGET_DIR/debug/cascading-relay-e2e" --relay-a-url "$relay_a_url" --relay-b-url "$relay_b_url" "$@"
}

# `run_mix <relay-a image> <relay-b image>`
run_mix() {
  export RELAY_A_IMAGE="$1" RELAY_B_IMAGE="$2"
  echo "--- relay-a: $RELAY_A_IMAGE, relay-b: $RELAY_B_IMAGE ---"
  docker compose up -d --wait --no-deps --force-recreate relay-a relay-b
  run_old_client
  run_goaway_scenario run_old_client
}

run_mix moqt-relay:local "$old_relay_image"
run_mix "$old_relay_image" moqt-relay:local
