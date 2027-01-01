#!/usr/bin/env bash
# Checks every instance of every model exhaustively with TLC and compares the
# outcome of its `safety` invariant with the expectation below.
#
# Usage (Java 21+, python3, and curl on PATH):  docs/architecture/moqt/models/check.sh [file.qnt ...]
# A file is relative to this directory (../../relay/models/track.qnt); the default is every model of every package.
# QUINT overrides the quint command (default: npx @informalsystems/quint@0.34.0).
# SHARD=1/2 checks every second instance, from the first; SHARD=2/2 checks the others.
set -uo pipefail
cd "$(dirname "$0")"
QUINT=${QUINT:-"npx --yes @informalsystems/quint@0.34.0"}
# The Apalache release quint 0.34.0 uses; quint keeps it under QUINT_HOME.
APALACHE_VERSION=0.62.4
# Of the release asset apalache.tgz, as in the release's sha256sum.txt.
APALACHE_SHA256=8ac8488422c30d552735bae11b92a2d014d8e02e8608702acc08f9a2d8a9abb2
apalache_dist=${QUINT_HOME:-$HOME/.quint}/apalache-dist-$APALACHE_VERSION

# Each instance module is preceded by `// expect: ok` (its `safety` holds) or
# `// expect: violation` (it models a known defect, or turns off a guard to
# show the invariant is not vacuous).

# One Apalache server translates every instance. Left to itself, quint starts a
# server per run on port 8822 and exits without waiting for it to stop, so the
# next run's server can find the port still taken. A free port keeps other
# checkouts' runs apart.
if [ ! -x "$apalache_dist/apalache/bin/apalache-mc" ]; then
  # Unpack in a private directory and move it into place atomically, so parallel
  # runs never see or overwrite a partial distribution.
  mkdir -p "$apalache_dist"
  download_dir=$(mktemp -d "$apalache_dist/download-XXXXXX")
  if ! curl -fsSL -o "$download_dir/apalache.tgz" \
      "https://github.com/apalache-mc/apalache/releases/download/v$APALACHE_VERSION/apalache.tgz"; then
    rm -rf "$download_dir"
    exit 1
  fi
  actual=$( (sha256sum "$download_dir/apalache.tgz" 2>/dev/null || shasum -a 256 "$download_dir/apalache.tgz") | cut -d' ' -f1)
  if [ "$actual" != "$APALACHE_SHA256" ]; then
    echo "apalache.tgz has SHA-256 $actual, expected $APALACHE_SHA256" >&2
    rm -rf "$download_dir"
    exit 1
  fi
  if ! tar -xzf "$download_dir/apalache.tgz" -C "$download_dir"; then
    rm -rf "$download_dir"
    exit 1
  fi
  if ! python3 -c 'import os, sys; os.rename(sys.argv[1], sys.argv[2])' \
      "$download_dir/apalache" "$apalache_dist/apalache" 2>/dev/null; then
    # Another run moved a complete copy into place first.
    if [ ! -x "$apalache_dist/apalache/bin/apalache-mc" ]; then
      rm -rf "$download_dir"
      echo "$apalache_dist/apalache is incomplete; remove it and rerun" >&2
      exit 1
    fi
  fi
  rm -rf "$download_dir"
fi
server=
server_dir=
cleanup() {
  [ -n "$server" ] && kill "$server" 2>/dev/null
  [ -n "$server" ] && wait "$server" 2>/dev/null
  [ -n "$server_dir" ] && rm -rf "$server_dir"
}
trap cleanup EXIT
attempts=0
while :; do
  attempts=$((attempts + 1))
  # Probe the wildcard address the server binds, so the port is free on every
  # interface, not just loopback.
  port=$(python3 -c 'import socket
try:
    s = socket.socket(socket.AF_INET6)
    s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
    s.bind(("::", 0))
except OSError:
    s = socket.socket()
    s.bind(("0.0.0.0", 0))
print(s.getsockname()[1])')
  server_dir=$(mktemp -d)
  (cd "$server_dir" && exec "$apalache_dist/apalache/bin/apalache-mc" server --port="$port") >"$server_dir/log" 2>&1 &
  server=$!
  until (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; do
    if ! kill -0 $server 2>/dev/null; then
      if [ $attempts -lt 5 ] && grep -q 'Address already in use' "$server_dir/log"; then
        # Another process took the port between the probe closing and the bind.
        rm -rf "$server_dir"
        server_dir=
        server=
        continue 2
      fi
      echo "the Apalache server did not start on port $port:" >&2
      cat "$server_dir/log" >&2
      exit 1
    fi
    sleep 0.1
  done
  break
done

IFS=/ read -r shard shards <<<"${SHARD:-1/1}"
if ! [[ $shard =~ ^[1-9]$ && $shards =~ ^[1-9]$ ]] || ((shard > shards)); then
  echo "SHARD is $SHARD, expected a form like 1/2" >&2
  exit 1
fi

files=("$@")
[ ${#files[@]} -eq 0 ] && files=(../../*/models/*.qnt)
failed=0
instance=0
for file in "${files[@]}"; do
  [ -f "$file" ] || { echo "no model $file" >&2; exit 1; }
  while read -r want main; do
    ((instance++ % shards == shard - 1)) || continue
    out=$($QUINT verify --backend tlc --server-endpoint "localhost:$port" --apalache-version "$APALACHE_VERSION" \
      --main "$main" --invariant safety "$file" 2>&1)
    got=$(grep -oE '^\[(ok|violation)\]' <<<"$out" | head -1 | tr -d '[]')
    states=$(grep -oE '[0-9,]+ distinct states' <<<"$out" | tail -1)
    if [[ $got == "$want" ]]; then mark=PASS; else mark=FAIL; failed=1; fi
    printf '%s %-55s expected %-9s got %-9s %s\n' "$mark" "$main" "$want" "${got:-error}" "$states"
    [[ -n $got ]] || tail -n 20 <<<"$out" | sed 's/^/    /'
  done < <(awk '/^\/\/ expect: / { want = $3 } /^module / && want { print want, $2; want = "" }' "$file")
done
exit $failed
