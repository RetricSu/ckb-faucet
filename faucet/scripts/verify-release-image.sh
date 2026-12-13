#!/usr/bin/env bash
# Pre-publication verification of the official Pudge release image.
#
# Runs against the pulled, digest-staged multi-arch artifact before the
# official v0.1.0 tag is written (or against a local candidate build):
#   0. Optional immutable binding (--expected-repo-digest <image>@sha256:...):
#      local image .RepoDigests must contain the exact staged manifest digest.
#   1. OCI metadata: org.opencontainers.image.{version,revision,source,created,title}
#      must match the exact release coordinates (full 40-char git revision,
#      https source URL, non-unknown ISO-8601 UTC creation timestamp).
#   2. Real-only boundary: `--help` advertises "real Pudge" and exposes no
#      mock options.
#   3. Startup fail-closed: bare start without secrets and start with a
#      missing secret file both exit non-zero.
#   4. Optional real startup smoke test (--stub-bin): boots the image in
#      real Pudge intake-only mode against a loopback pudge_stub with a
#      synthetic 0600 key, then asserts /healthz and /api/config
#      (mode=pudge-real, network=ckb_testnet, assets=["ckb"]).
set -euo pipefail

IMAGE=""
VERSION=""
REVISION=""
SOURCE=""
CREATED=""
STUB_BIN=""
EXPECTED_REPO_DIGEST=""

cleanup() {
  local code=$?
  trap - EXIT INT TERM
  if [ -n "${CONTAINER_ID:-}" ]; then
    if [ "$code" -ne 0 ]; then docker logs "$CONTAINER_ID" >&2 || true; fi
    docker stop "$CONTAINER_ID" >/dev/null 2>&1 || true
  fi
  if [ -n "${STUB_PID:-}" ]; then
    kill "$STUB_PID" 2>/dev/null || true
    wait "$STUB_PID" 2>/dev/null || true
  fi
  if [ -n "${TMP_DIR:-}" ]; then rm -rf "$TMP_DIR"; fi
  exit "$code"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

usage() {
  cat <<'EOF'
Usage: bash faucet/scripts/verify-release-image.sh \
  --image REF --version v0.1.0 --revision FULL_GIT_SHA --source HTTPS_URL \
  [--created ISO8601] [--stub-bin PATH] [--expected-repo-digest REF@sha256:DIGEST]
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --image|--version|--revision|--source|--created|--stub-bin|--expected-repo-digest)
      [ $# -ge 2 ] || { echo "$1 requires a value" >&2; exit 2; }
      case "$1" in
        --image) IMAGE="$2" ;;
        --version) VERSION="$2" ;;
        --revision) REVISION="$2" ;;
        --source) SOURCE="$2" ;;
        --created) CREATED="$2" ;;
        --stub-bin) STUB_BIN="$2" ;;
        --expected-repo-digest) EXPECTED_REPO_DIGEST="$2" ;;
      esac
      shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

step() { echo; echo "===== $* ====="; }
fail() { echo "FAIL: $*" >&2; exit 1; }

[ -n "$IMAGE" ] || fail "--image is required"
[ "$VERSION" = "v0.1.0" ] || fail "--version must be canonical v0.1.0 (got '$VERSION')"
[[ "$REVISION" =~ ^[0-9a-f]{40}$ ]] || fail "--revision must be a full 40-char lowercase git commit SHA"
case "$SOURCE" in https://*) ;; *) fail "--source must be an https:// URL" ;; esac
! echo "$SOURCE" | grep -q '[[:space:]]' || fail "--source must not contain whitespace"
if [ -z "$CREATED" ]; then
  CREATED="$(docker image inspect "$IMAGE" --format '{{ index .Config.Labels "org.opencontainers.image.created" }}' 2>/dev/null || true)"
fi
[[ "$CREATED" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]] \
  || fail "--created '$CREATED' is not an ISO-8601 UTC timestamp (or is unknown)"

step "1/4 Verify OCI metadata labels on ${IMAGE}"
LABELS="$(docker image inspect "$IMAGE" --format '{{json .Config.Labels}}')" \
  || fail "could not inspect image $IMAGE"
python3 - "$LABELS" "$VERSION" "$REVISION" "$SOURCE" "$CREATED" <<'EOF'
import json, sys
raw, ver, rev, src, created = sys.argv[1:6]
labels = json.loads(raw) or {}
def check(key, want):
    got = labels.get(key)
    if got != want:
        raise SystemExit(f"FAIL: OCI label {key}={got!r} != expected {want!r}")
check("org.opencontainers.image.version", ver)
check("org.opencontainers.image.revision", rev)
check("org.opencontainers.image.source", src)
check("org.opencontainers.image.created", created)
if not labels.get("org.opencontainers.image.title"):
    raise SystemExit("FAIL: OCI label org.opencontainers.image.title is missing")
print(f"Verified OCI labels: version={ver} revision={rev} source={src} created={created}")
EOF

if [ -n "$EXPECTED_REPO_DIGEST" ]; then
  REPO_DIGESTS="$(docker image inspect "$IMAGE" --format '{{json .RepoDigests}}')"
  python3 - "$REPO_DIGESTS" "$EXPECTED_REPO_DIGEST" <<'EOF'
import json, sys
digests = json.loads(sys.argv[1]) or []
if sys.argv[2] not in digests:
    raise SystemExit(f"FAIL: local image RepoDigests {digests} does not contain staged {sys.argv[2]}")
print(f"Bound local image to immutable staged manifest: {sys.argv[2]}")
EOF
fi

step "2/4 Verify real-only binary boundary"
IMG_HELP="$(docker run --rm "$IMAGE" --help)" || fail "image --help failed"
echo "$IMG_HELP" | grep -qi "real Pudge" || fail "image --help does not advertise real Pudge mode"
if echo "$IMG_HELP" | grep -qi "mock"; then
  fail "release image --help exposes mock options"
fi
echo "Real-only boundary OK: --help advertises real Pudge and exposes no mock flags"

step "3/4 Verify fail-closed startup without valid runtime config"
set +e
docker run --rm "$IMAGE" >/dev/null 2>&1
BARE_CODE=$?
set -e
[ "$BARE_CODE" -ne 0 ] || fail "release image started without explicit secrets (must fail closed)"
set +e
docker run --rm -e FAUCET_PUDGE_SECRETS=/nonexistent/missing-key.json "$IMAGE" >/dev/null 2>&1
MISSING_CODE=$?
set -e
[ "$MISSING_CODE" -ne 0 ] || fail "release image started with a missing Pudge secret file (must fail closed)"
echo "Fail-closed startup OK: bare_exit=$BARE_CODE missing_secret_exit=$MISSING_CODE"

step "4/4 Verify real Pudge startup smoke test"
if [ -z "$STUB_BIN" ]; then
  echo "Skipped (--stub-bin not supplied)"
else
  [ -x "$STUB_BIN" ] || fail "stub binary $STUB_BIN is not executable"
  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/faucet-release-smoke.XXXXXX")"
  ADDRESSES="$("$STUB_BIN" --gen-synthetic-keys "$TMP_DIR/secrets")"
  CKB_ADDR="$(echo "$ADDRESSES" | sed -n '1p')"
  CWBTC_ADDR="$(echo "$ADDRESSES" | sed -n '2p')"
  for f in ckb-hot.json cwbtc-hot.json; do
    if [ "$(uname -s)" = "Darwin" ]; then
      MODE="$(stat -f '%Lp' "$TMP_DIR/secrets/$f")"
    else
      MODE="$(stat -c '%a' "$TMP_DIR/secrets/$f")"
    fi
    [ "$MODE" = "600" ] || fail "synthetic key $f has mode $MODE, expected 600"
  done
  STUB_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
  STUB_BIND="127.0.0.1:${STUB_PORT}"
  PROBE_HOST="127.0.0.1"
  if [ "$(uname -s)" != "Darwin" ]; then
    GW_IP="$(docker network inspect bridge --format '{{(index .IPAM.Config 0).Gateway}}' 2>/dev/null || true)"
    STUB_BIND="${GW_IP:-0.0.0.0}:${STUB_PORT}"
    if [ -n "$GW_IP" ]; then PROBE_HOST="$GW_IP"; fi
    "$STUB_BIN" --addr "$STUB_BIND" --ckb-address "$CKB_ADDR" --cwbtc-address "$CWBTC_ADDR" --allow-non-loopback \
      >"$TMP_DIR/stub.log" 2>&1 &
  else
    "$STUB_BIN" --addr "$STUB_BIND" --ckb-address "$CKB_ADDR" --cwbtc-address "$CWBTC_ADDR" \
      >"$TMP_DIR/stub.log" 2>&1 &
  fi
  STUB_PID=$!
  READY=0
  for _ in $(seq 1 40); do
    if curl -fsS --max-time 5 "http://${PROBE_HOST}:${STUB_PORT}/__stats" >/dev/null 2>&1; then READY=1; break; fi
    sleep 0.25
  done
  [ "$READY" = "1" ] || { cat "$TMP_DIR/stub.log" >&2 || true; fail "loopback pudge_stub did not become ready"; }

  # Run as the invoking host uid:gid so native Linux bind mounts of the
  # 0600 host-owned synthetic key remain readable inside the container.
  CONTAINER_ID="$(docker run -d --rm --user "$(id -u):$(id -g)" --add-host host.docker.internal:host-gateway \
    -e FAUCET_DB=/tmp/release-gate.db \
    -e FAUCET_NO_SENDER=true \
    -e FAUCET_REAL_CWBTC=false \
    -e FAUCET_PUDGE_SECRETS=/run/secrets/ckb-hot.json \
    -e FAUCET_PUDGE_RPC="http://host.docker.internal:${STUB_PORT}" \
    -e FAUCET_PUDGE_INDEXER="http://host.docker.internal:${STUB_PORT}" \
    -v "$TMP_DIR/secrets/ckb-hot.json:/run/secrets/ckb-hot.json:ro" \
    -p 127.0.0.1:0:3000 \
    "$IMAGE")"
  HOST_PORT="$(docker port "$CONTAINER_ID" 3000/tcp | head -1 | awk -F: '{print $NF}')"
  [ -n "$HOST_PORT" ] || fail "could not determine mapped host port for smoke container"
  HEALTHY=0
  for _ in $(seq 1 60); do
    if ! docker ps --format '{{.ID}}' | grep -q "^${CONTAINER_ID:0:12}"; then
      fail "release container exited during startup smoke test"
    fi
    HEALTH="$(curl -fsS --max-time 5 "http://127.0.0.1:${HOST_PORT}/healthz" 2>/dev/null || true)"
    if [ "$HEALTH" = '{"status":"ok"}' ]; then HEALTHY=1; break; fi
    sleep 0.5
  done
  [ "$HEALTHY" = "1" ] || fail "release container did not become healthy in real Pudge mode"
  CONFIG="$(curl -fsS --max-time 5 "http://127.0.0.1:${HOST_PORT}/api/config")"
  python3 - "$CONFIG" <<'EOF'
import json, sys
cfg = json.loads(sys.argv[1])
assert cfg["mode"] == "pudge-real", cfg
assert cfg["network"] == "ckb_testnet", cfg
assert cfg["assets"] == ["ckb"], cfg
EOF
  echo "Startup smoke OK: /healthz=$HEALTH /api/config=$CONFIG"
fi

echo "PASS: release image ${IMAGE} verified (version=${VERSION}, revision=${REVISION})"
