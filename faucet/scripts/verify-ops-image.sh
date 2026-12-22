#!/usr/bin/env bash
# Offline smoke test for a local tag or an immutable linux/amd64 manifest.
set -euo pipefail
image="${1:?expected an ops image reference}"
docker run --rm --network none "$image" --help | grep -i 'split UTXOs'
docker run --rm --network none --entrypoint sh "$image" -ec '
  test "$(id -u)" = 10001
  test "$FAUCET_OPS_EVIDENCE_DIR" = /evidence
  test -x /usr/local/bin/inventory_snapshot
  test ! -e /usr/local/bin/faucet
  touch /evidence/probe
  faucet-ops status --tag smoke 2>&1 | grep /evidence/smoke.json
'
