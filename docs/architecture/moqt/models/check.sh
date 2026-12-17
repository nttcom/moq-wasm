#!/usr/bin/env bash
# Checks every instance of every model exhaustively with TLC and compares the
# outcome of its `safety` invariant with the expectation below.
#
# Usage (Java 21+, python3, and curl on PATH):  docs/architecture/moqt/models/check.sh [file.qnt ...]
# A file is relative to this directory (../../relay/models/track.qnt); the default is every model of every package.
# QUINT overrides the quint command (default: npx @informalsystems/quint@0.34.0).
set -uo pipefail
cd "$(dirname "$0")"
QUINT=${QUINT:-"npx --yes @informalsystems/quint@0.34.0"}
# The Apalache release quint 0.34.0 uses; quint keeps it under QUINT_HOME.
APALACHE_VERSION=0.62.4
apalache_dist=${QUINT_HOME:-$HOME/.quint}/apalache-dist-$APALACHE_VERSION

# Each instance module is preceded by `// expect: ok` (its `safety` holds) or
# `// expect: violation` (it models a known defect, or turns off a guard to
# show the invariant is not vacuous).

# One Apalache server translates every instance. Left to itself, quint starts a
# server per run on port 8822 and exits without waiting for it to stop, so the
# next run's server can find the port still taken. A free port keeps other
# checkouts' runs apart.
if [ ! -x "$apalache_dist/apalache/bin/apalache-mc" ]; then
  mkdir -p "$apalache_dist"
  curl -fsSL "https://github.com/apalache-mc/apalache/releases/download/v$APALACHE_VERSION/apalache.tgz" |
    tar -xz -C "$apalache_dist" || exit 1
fi
server_dir=$(mktemp -d)
port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
(cd "$server_dir" && exec "$apalache_dist/apalache/bin/apalache-mc" server --port="$port") >"$server_dir/log" 2>&1 &
server=$!
trap 'kill $server 2>/dev/null; wait $server 2>/dev/null; rm -rf "$server_dir"' EXIT
until (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; do
  if ! kill -0 $server 2>/dev/null; then
    echo "the Apalache server did not start on port $port:" >&2
    cat "$server_dir/log" >&2
    exit 1
  fi
  sleep 0.1
done

files=("$@")
[ ${#files[@]} -eq 0 ] && files=(../../*/models/*.qnt)
failed=0
for file in "${files[@]}"; do
  while read -r want main; do
    out=$($QUINT verify --backend tlc --server-endpoint "localhost:$port" --apalache-version "$APALACHE_VERSION" \
      --main "$main" --invariant safety "$file" 2>&1)
    got=$(grep -oE '^\[(ok|violation)\]' <<<"$out" | head -1 | tr -d '[]')
    states=$(grep -oE '[0-9,]+ distinct states' <<<"$out" | head -1)
    if [[ $got == "$want" ]]; then mark=PASS; else mark=FAIL; failed=1; fi
    printf '%s %-55s expected %-9s got %-9s %s\n' "$mark" "$main" "$want" "${got:-error}" "$states"
    [[ -n $got ]] || tail -n 20 <<<"$out" | sed 's/^/    /'
  done < <(awk '/^\/\/ expect: / { want = $3 } /^module / && want { print want, $2; want = "" }' "$file")
done
exit $failed
