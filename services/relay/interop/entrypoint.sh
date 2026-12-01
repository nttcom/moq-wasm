#!/bin/sh
set -eu
export RELAY_PORT="${MOQT_PORT:-4443}"
exec /usr/local/bin/relay
