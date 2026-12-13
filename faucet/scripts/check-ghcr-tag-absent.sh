#!/usr/bin/env bash
# Fail-closed remote tag absence check for the official Pudge GHCR image.
#
# Exit 0 ONLY when `docker buildx imagetools inspect` returns a definite
# not-found response for <image:tag>. Exit 1 when the tag already exists OR
# when the registry cannot be queried reliably (401/403/auth/network/TLS/etc.).
# Uses DOCKER_CONFIG from the environment when provided.
set -euo pipefail

REF="${1:-}"
if [ -z "$REF" ] || [ $# -ne 1 ]; then
  echo "Usage: bash faucet/scripts/check-ghcr-tag-absent.sh <image:tag>" >&2
  exit 2
fi

OUT="$(mktemp "${TMPDIR:-/tmp}/faucet-tag-check.XXXXXX")"
trap 'rm -f "$OUT"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if docker buildx imagetools inspect "$REF" >"$OUT" 2>&1; then
  echo "FAIL: remote tag $REF already exists; refusing to overwrite an existing version" >&2
  exit 1
fi

# Buildx/containerd report a missing manifest as "<ref>: not found" (or
# "manifest unknown" on some registry backends). Any other failure (auth,
# network, TLS, missing docker, timeout) must block the release.
if grep -Eqi '(: not found|manifest unknown|MANIFEST_UNKNOWN)' "$OUT"; then
  echo "OK: confirmed $REF is absent from the registry"
  exit 0
fi

echo "FAIL: could not reliably confirm $REF is absent; refusing to push" >&2
sed 's/^/  registry: /' "$OUT" >&2
exit 1
