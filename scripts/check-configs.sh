#!/bin/sh
# Validates every example configuration with the real loader.
set -eu
cd "$(dirname "$0")/.."
bin=${SLUICE_BIN:-./target/release/sluice}
for f in config/*.toml config/examples/*.toml deploy/docker/*.toml; do
  "$bin" config validate "$f" -q >/dev/null && echo "ok   $f" || { echo "FAIL $f"; exit 1; }
done
