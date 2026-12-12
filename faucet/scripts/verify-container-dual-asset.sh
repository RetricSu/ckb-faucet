#!/usr/bin/env bash
# Repeatable offline container acceptance for the Pudge dual-asset faucet.
#
# Coverage boundary:
#   * Builds the real release image from faucet/Dockerfile (`cargo build --locked`).
#   * Generates synthetic 0600 hot-wallet keys in a temporary directory outside
#     the repo (never committed, deleted on exit).
#   * Runs a loopback-only stub Pudge node + indexer (examples/pudge_stub.rs)
#     and starts the dual-asset real-mode container via faucet/compose.yaml +
#     compose.dual-asset.yaml against an isolated Docker named volume + port.
#   * Exercises: container startup + healthcheck, GET /healthz, GET /api/config,
#     CKB + cWBTC POST /api/claims -> queued -> confirmed (real ckb-sdk tx
#     construction/signing + Pudge gate + SQLite occupancy + broadcast),
#     idempotency + 409 conflict, container restart persistence without
#     duplicate broadcast, wallet-isolation startup refusal, CKB-only +
#     intake-only (paused) Compose modes, and image/sample credential hygiene.
#   * Does NOT touch a real CKB node, real testnet funds, or production secrets.
#
# Usage (from repo root or faucet/):
#   bash faucet/scripts/verify-container-dual-asset.sh
#
# Prerequisites: Docker Engine/Desktop with BuildKit, cargo, python3. On native
# Linux, host 0600 files keep their owner inside the container; run the script
# from an account whose files are readable by uid 10001 (or chown a copy of
# your own test keys to 10001:10001 first — never relax the 0600 mode).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RUN_ID="verify-$$"
IMAGE="pudge-faucet:${RUN_ID}"
PROJECT="pudge-faucet-${RUN_ID}"
VOLUME="pudge-faucet-data-${RUN_ID}"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/faucet-container-verify.XXXXXX")"

free_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}

STUB_PORT="$(free_port)"
HOST_PORT="$(free_port)"
while [ "$HOST_PORT" = "$STUB_PORT" ]; do HOST_PORT="$(free_port)"; done

# Docker Desktop on macOS forwards host.docker.internal to host loopback;
# native Linux maps host.docker.internal to the docker bridge gateway.
STUB_BIND="127.0.0.1:${STUB_PORT}"
STUB_NON_LOOPBACK=0
if [ "$(uname -s)" != "Darwin" ]; then
  # Prefer the docker0 bridge gateway so the stub is not exposed on LAN
  # interfaces; fall back to 0.0.0.0 only if the gateway cannot be detected.
  GW_IP="$(docker network inspect bridge --format '{{(index .IPAM.Config 0).Gateway}}' 2>/dev/null || true)"
  STUB_BIND="${GW_IP:-0.0.0.0}:${STUB_PORT}"
  STUB_NON_LOOPBACK=1
fi

step() { echo; echo "===== $* ====="; }
fail() { echo "FAIL: $*" >&2; exit 1; }

cleanup() {
  local code=$?
  trap - EXIT INT TERM
  if [ -n "${STUB_PID:-}" ]; then
    kill "$STUB_PID" 2>/dev/null || true
    wait "$STUB_PID" 2>/dev/null || true
  fi
  if [ "${KEEP_FAILED:-0}" = "1" ] && [ "$code" -ne 0 ]; then
    echo "Keeping failed verification workspace for inspection: $TMP"
    echo "Compose logs:"
    FAUCET_CKB_SECRET_FILE="$TMP/secrets/ckb-hot.json" \
    FAUCET_CWBTC_SECRET_FILE="$TMP/secrets/cwbtc-hot.json" \
      docker compose -p "$PROJECT" -f "$ROOT/compose.yaml" -f "$ROOT/compose.dual-asset.yaml" logs >&2 || true
  else
    FAUCET_CKB_SECRET_FILE="$TMP/secrets/ckb-hot.json" \
    FAUCET_CWBTC_SECRET_FILE="$TMP/secrets/cwbtc-hot.json" \
      docker compose -p "$PROJECT" -f "$ROOT/compose.yaml" -f "$ROOT/compose.dual-asset.yaml" down -v --remove-orphans >/dev/null 2>&1 || true
    # Compose `down -v` leaves custom-named volumes (FAUCET_VOLUME_NAME) behind.
    docker volume rm "$VOLUME" >/dev/null 2>&1 || true
    if [ -n "${INTAKE_PROJECT:-}" ]; then
      FAUCET_CKB_SECRET_FILE="$TMP/secrets/ckb-hot.json" \
      FAUCET_CWBTC_SECRET_FILE="$TMP/secrets/cwbtc-hot.json" \
        docker compose -p "$INTAKE_PROJECT" -f "$ROOT/compose.yaml" down -v --remove-orphans >/dev/null 2>&1 || true
      docker volume rm "${INTAKE_VOLUME:-}" >/dev/null 2>&1 || true
    fi
    docker rmi "$IMAGE" >/dev/null 2>&1 || true
    rm -rf "$TMP"
  fi
  exit "$code"
}
trap cleanup EXIT INT TERM

compose() {
  FAUCET_COMPOSE_PROJECT="$PROJECT" \
  FAUCET_IMAGE="$IMAGE" \
  FAUCET_PORT="$HOST_PORT" \
  FAUCET_VOLUME_NAME="$VOLUME" \
  FAUCET_CKB_SECRET_FILE="$TMP/secrets/ckb-hot.json" \
  FAUCET_CWBTC_SECRET_FILE="$TMP/secrets/cwbtc-hot.json" \
  FAUCET_PUDGE_RPC="http://host.docker.internal:${STUB_PORT}" \
  FAUCET_PUDGE_INDEXER="http://host.docker.internal:${STUB_PORT}" \
  FAUCET_SENDER_POLL_MS=500 \
    docker compose -p "$PROJECT" -f "$ROOT/compose.yaml" -f "$ROOT/compose.dual-asset.yaml" "$@"
}

wait_healthy() {
  local cid="$1" i
  for i in $(seq 1 60); do
    local status
    status="$(docker inspect --format '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$cid" 2>/dev/null || true)"
    if [ "$status" = "healthy" ]; then return 0; fi
    if [ "$status" = "unhealthy" ] || ! docker ps --format '{{.ID}}' | grep -q "^${cid:0:12}"; then
      docker logs "$cid" >&2 || true
      fail "container $cid did not become healthy (status=$status)"
    fi
    sleep 1
  done
  docker logs "$cid" >&2 || true
  fail "timed out waiting for container $cid to become healthy"
}

step "1/8 Offline locked Rust tests (real-only default + local-mock suite) + build loopback stub"
cargo test --offline --locked --manifest-path "$ROOT/Cargo.toml"
cargo test --offline --locked --features local-mock --manifest-path "$ROOT/Cargo.toml"
cargo build --offline --locked --features local-mock --manifest-path "$ROOT/Cargo.toml" --example pudge_stub

step "2/8 Build container image ($IMAGE) + verify real-only binary boundary"
docker build -t "$IMAGE" "$ROOT"
IMG_HELP="$(docker run --rm "$IMAGE" --help)"
! echo "$IMG_HELP" | grep -qi "mock" || fail "release image --help still exposes mock options"
set +e
docker run --rm "$IMAGE" >/dev/null 2>&1
BARE_CODE=$?
set -e
[ "$BARE_CODE" -ne 0 ] || fail "release image started without explicit DB/secrets (must fail closed)"
echo "Release image boundary OK: --help has no mock options, bare start exits $BARE_CODE"

step "3/8 Generate synthetic 0600 keys + start loopback Pudge stub (port $STUB_PORT)"
ADDRESSES="$("$ROOT/target/debug/examples/pudge_stub" --gen-synthetic-keys "$TMP/secrets")"
CKB_ADDR="$(echo "$ADDRESSES" | sed -n '1p')"
CWBTC_ADDR="$(echo "$ADDRESSES" | sed -n '2p')"
for f in ckb-hot.json cwbtc-hot.json; do
  MODE="$(stat -f '%Lp' "$TMP/secrets/$f" 2>/dev/null || stat -c '%a' "$TMP/secrets/$f")"
  [ "$MODE" = "600" ] || fail "synthetic key $f has mode $MODE, expected 600"
done
if [ "$STUB_NON_LOOPBACK" = "1" ]; then
  "$ROOT/target/debug/examples/pudge_stub" --addr "$STUB_BIND" \
    --ckb-address "$CKB_ADDR" --cwbtc-address "$CWBTC_ADDR" --allow-non-loopback \
    > "$TMP/stub.log" 2>&1 &
else
  "$ROOT/target/debug/examples/pudge_stub" --addr "$STUB_BIND" \
    --ckb-address "$CKB_ADDR" --cwbtc-address "$CWBTC_ADDR" \
    > "$TMP/stub.log" 2>&1 &
fi
STUB_PID=$!
for _ in $(seq 1 20); do
  curl -fsS --max-time 10 "http://127.0.0.1:${STUB_PORT}/__stats" >/dev/null 2>&1 && break
  sleep 0.25
done
curl -fsS --max-time 10 "http://127.0.0.1:${STUB_PORT}/__stats" >/dev/null || fail "stub did not start"

step "4/8 Start dual-asset container (host port $HOST_PORT, volume $VOLUME)"
compose up -d --no-build
CID="$(compose ps -q faucet)"
[ -n "$CID" ] || fail "faucet container did not start"
wait_healthy "$CID"

HEALTH="$(curl -fsS --max-time 10 "http://127.0.0.1:${HOST_PORT}/healthz")"
[ "$HEALTH" = '{"status":"ok"}' ] || fail "unexpected /healthz: $HEALTH"
echo "/healthz -> $HEALTH"

CONFIG="$(curl -fsS --max-time 10 "http://127.0.0.1:${HOST_PORT}/api/config")"
echo "/api/config -> $CONFIG"
python3 -c '
import json, sys
cfg = json.loads(sys.argv[1])
assert cfg["mode"] == "pudge-real", cfg
assert cfg["network"] == "ckb_testnet", cfg
assert cfg["assets"] == ["ckb", "cwbtc"], cfg
' "$CONFIG" || fail "/api/config did not report dual-asset real mode"

step "5/8 Submit CKB + cWBTC claims and wait for confirmed batches"
CKB_REQ="container-verify-ckb-$$"
CW_REQ="container-verify-cwbtc-$$"
CKB_SUB="$(curl -fsS --max-time 10 -X POST "http://127.0.0.1:${HOST_PORT}/api/claims" -H 'content-type: application/json' \
  -d "{\"asset\":\"ckb\",\"address\":\"${CKB_ADDR}\",\"amount\":10000,\"request_id\":\"${CKB_REQ}\"}")"
CW_SUB="$(curl -fsS --max-time 10 -X POST "http://127.0.0.1:${HOST_PORT}/api/claims" -H 'content-type: application/json' \
  -d "{\"asset\":\"cwbtc\",\"address\":\"${CWBTC_ADDR}\",\"amount\":100,\"request_id\":\"${CW_REQ}\"}")"
echo "CKB POST -> $CKB_SUB"
echo "cWBTC POST -> $CW_SUB"
CKB_ID="$(echo "$CKB_SUB" | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["status"]=="queued"; print(d["id"])')"
CW_ID="$(echo "$CW_SUB" | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["status"]=="queued"; print(d["id"])')"

wait_confirmed() {
  local id="$1" body=""
  for _ in $(seq 1 40); do
    body="$(curl -fsS --max-time 10 "http://127.0.0.1:${HOST_PORT}/api/claims/${id}")"
    if [ "$(echo "$body" | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')" = "confirmed" ]; then
      echo "$body"
      return 0
    fi
    sleep 0.5
  done
  echo "$body"
  fail "claim $id did not reach confirmed"
}

CKB_DONE="$(wait_confirmed "$CKB_ID")"
CW_DONE="$(wait_confirmed "$CW_ID")"
echo "CKB GET -> $CKB_DONE"
echo "cWBTC GET -> $CW_DONE"

STATS="$(curl -fsS --max-time 10 "http://127.0.0.1:${STUB_PORT}/__stats")"
python3 - "$CKB_DONE" "$CW_DONE" "$STATS" <<'EOF'
import json, sys
ckb, cw, stats = map(json.loads, sys.argv[1:4])
txs = stats["transactions"]
assert stats["send_calls"] == 2, stats
by_hash = {t["tx_hash"]: t for t in txs}
assert by_hash[ckb["tx_hash"]]["kind"] == "ckb", stats
assert by_hash[cw["tx_hash"]]["kind"] == "cwbtc", stats
assert by_hash[cw["tx_hash"]]["inputs"] == 2, "cWBTC batch must spend token + plain CKB cells"
print(f"Stub verified: {len(txs)} batches, spent_outpoints={stats['spent_outpoints']}, rpc_calls={stats['rpc_calls']}")
EOF

step "6/8 Idempotency, conflict, and container restart persistence"
RETRY="$(curl -fsS --max-time 10 -X POST "http://127.0.0.1:${HOST_PORT}/api/claims" -H 'content-type: application/json' \
  -d "{\"asset\":\"ckb\",\"address\":\"${CKB_ADDR}\",\"amount\":10000,\"request_id\":\"${CKB_REQ}\"}")"
python3 -c '
import json, sys
d = json.loads(sys.argv[1]); orig = json.loads(sys.argv[2])
assert d["deduped"] is True and d["id"] == orig["id"] and d["status"] == "confirmed", d
' "$RETRY" "$CKB_SUB" || fail "idempotent retry mismatch"
echo "Idempotent retry -> $RETRY"

CONFLICT_CODE="$(curl -sS --max-time 10 -o "$TMP/conflict.json" -w '%{http_code}' -X POST "http://127.0.0.1:${HOST_PORT}/api/claims" \
  -H 'content-type: application/json' \
  -d "{\"asset\":\"ckb\",\"address\":\"${CKB_ADDR}\",\"amount\":100000,\"request_id\":\"${CKB_REQ}\"}")"
[ "$CONFLICT_CODE" = "409" ] || fail "expected 409 conflict, got $CONFLICT_CODE"
echo "Conflicting request_id -> HTTP $CONFLICT_CODE $(cat "$TMP/conflict.json")"

compose restart faucet >/dev/null
CID="$(compose ps -q faucet)"
wait_healthy "$CID"
AFTER="$(curl -fsS --max-time 10 "http://127.0.0.1:${HOST_PORT}/api/claims/${CKB_ID}")"
[ "$AFTER" = "$CKB_DONE" ] || fail "claim changed across container restart: $AFTER vs $CKB_DONE"
STATS_AFTER="$(curl -fsS --max-time 10 "http://127.0.0.1:${STUB_PORT}/__stats")"
python3 - "$STATS" "$STATS_AFTER" <<'EOF'
import json, sys
before, after = map(json.loads, sys.argv[1:3])
# Restart re-runs the read-only Pudge chain/genesis gate, but must never
# broadcast again or alter the committed set / spent outpoints.
for key in ("send_calls", "transactions", "spent_outpoints"):
    assert after[key] == before[key], (key, before, after)
EOF
echo "Restart persistence OK: claim $CKB_ID unchanged, stub send_calls still 2"
echo "Volume files: $(docker run --rm -v "${VOLUME}:/data:ro" --entrypoint ls "$IMAGE" -1 /data | tr '\n' ' ')"

INTAKE_PROJECT="pudge-faucet-intake-${RUN_ID}"
INTAKE_VOLUME="pudge-faucet-intake-data-${RUN_ID}"
INTAKE_PORT="$(free_port)"

step "7/8 CKB-only + intake-only Compose mode (single CKB key) & wallet-isolation guards"
# Dual-asset overlay must still fail fast without FAUCET_CWBTC_SECRET_FILE,
# while the CKB-only base file must validate with only a CKB key.
if env -u FAUCET_CWBTC_SECRET_FILE FAUCET_CKB_SECRET_FILE="$TMP/secrets/ckb-hot.json" \
    docker compose --env-file /dev/null -f "$ROOT/compose.yaml" -f "$ROOT/compose.dual-asset.yaml" config --quiet 2>/dev/null; then
  fail "dual-asset Compose validated without FAUCET_CWBTC_SECRET_FILE"
fi
env -u FAUCET_CWBTC_SECRET_FILE FAUCET_CKB_SECRET_FILE="$TMP/secrets/ckb-hot.json" \
  docker compose --env-file /dev/null -f "$ROOT/compose.yaml" config --quiet

FAUCET_COMPOSE_PROJECT="$INTAKE_PROJECT" \
FAUCET_IMAGE="$IMAGE" \
FAUCET_VOLUME_NAME="$INTAKE_VOLUME" \
FAUCET_PORT="$INTAKE_PORT" \
FAUCET_REAL_CWBTC=false \
FAUCET_NO_SENDER=true \
FAUCET_PUDGE_RPC="http://host.docker.internal:${STUB_PORT}" \
FAUCET_PUDGE_INDEXER="http://host.docker.internal:${STUB_PORT}" \
  env -u FAUCET_CWBTC_SECRET_FILE FAUCET_CKB_SECRET_FILE="$TMP/secrets/ckb-hot.json" \
  docker compose -p "$INTAKE_PROJECT" -f "$ROOT/compose.yaml" up -d --no-build >/dev/null
INTAKE_CID="$(env -u FAUCET_CWBTC_SECRET_FILE FAUCET_CKB_SECRET_FILE="$TMP/secrets/ckb-hot.json" docker compose -p "$INTAKE_PROJECT" -f "$ROOT/compose.yaml" ps -q faucet)"
wait_healthy "$INTAKE_CID"
! docker exec "$INTAKE_CID" test -e /run/secrets/cwbtc-hot.json || fail "CKB-only container mounted a cWBTC secret"
INTAKE_CFG="$(curl -fsS --max-time 10 "http://127.0.0.1:${INTAKE_PORT}/api/config")"
python3 -c '
import json, sys
cfg = json.loads(sys.argv[1])
assert cfg["mode"] == "pudge-real" and cfg["assets"] == ["ckb"], cfg
' "$INTAKE_CFG" || fail "CKB-only intake mode reported unexpected config: $INTAKE_CFG"
CW_OFF_CODE="$(curl -sS --max-time 10 -o "$TMP/cw-off.json" -w '%{http_code}' -X POST "http://127.0.0.1:${INTAKE_PORT}/api/claims" \
  -H 'content-type: application/json' \
  -d "{\"asset\":\"cwbtc\",\"address\":\"${CWBTC_ADDR}\",\"amount\":100,\"request_id\":\"intake-cw-off\"}")"
[ "$CW_OFF_CODE" = "503" ] || fail "expected 503 asset_unavailable for cWBTC in CKB-only mode, got $CW_OFF_CODE"
PAUSED_SUB="$(curl -fsS --max-time 10 -X POST "http://127.0.0.1:${INTAKE_PORT}/api/claims" -H 'content-type: application/json' \
  -d "{\"asset\":\"ckb\",\"address\":\"${CKB_ADDR}\",\"amount\":10000,\"request_id\":\"intake-paused-ckb\"}")"
PAUSED_ID="$(echo "$PAUSED_SUB" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')"
sleep 1.5
PAUSED_AFTER="$(curl -fsS --max-time 10 "http://127.0.0.1:${INTAKE_PORT}/api/claims/${PAUSED_ID}")"
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["status"] == "queued" and d["tx_hash"] is None, d
' "$PAUSED_AFTER" || fail "intake-only mode unexpectedly broadcast a claim: $PAUSED_AFTER"
echo "CKB-only + intake-only Compose OK (single CKB key, no cWBTC mount): /api/config assets=[ckb], cWBTC=503, CKB stays queued"
env -u FAUCET_CWBTC_SECRET_FILE FAUCET_CKB_SECRET_FILE="$TMP/secrets/ckb-hot.json" \
  docker compose -p "$INTAKE_PROJECT" -f "$ROOT/compose.yaml" down -v --remove-orphans >/dev/null 2>&1 || true
docker volume rm "$INTAKE_VOLUME" >/dev/null 2>&1 || true

set +e
ISO_LOG="$(docker run --rm --add-host host.docker.internal:host-gateway \
  -e FAUCET_DB=/tmp/isolation.db \
  -e FAUCET_REAL_CKB=true -e FAUCET_REAL_CWBTC=true \
  -e FAUCET_PUDGE_SECRETS=/run/secrets/ckb.json \
  -e FAUCET_PUDGE_CWBTC_SECRETS=/run/secrets/ckb.json \
  -e FAUCET_PUDGE_RPC="http://host.docker.internal:${STUB_PORT}" \
  -e FAUCET_PUDGE_INDEXER="http://host.docker.internal:${STUB_PORT}" \
  -v "$TMP/secrets/ckb-hot.json:/run/secrets/ckb.json:ro" \
  "$IMAGE" 2>&1)"
ISO_CODE=$?
set -e
[ "$ISO_CODE" -ne 0 ] || fail "container started with identical CKB/cWBTC wallets"
echo "$ISO_LOG" | grep -q "dedicated Pudge wallet different" || fail "unexpected isolation error: $ISO_LOG"
! echo "$ISO_LOG" | grep -q "4141414141414141" || fail "private key leaked in error log"
echo "Isolation refusal OK (exit=$ISO_CODE): $(echo "$ISO_LOG" | tail -1)"

step "8/8 Credential hygiene scan of image + sample files"
IMG_FILES="$(docker run --rm --entrypoint find "$IMAGE" / -type f 2>/dev/null || true)"
! echo "$IMG_FILES" | grep -E '\.db$|\.secrets|private_key|pudge_stub' || fail "image contains DB/secret/stub artifacts"
CKB_HEX="$(python3 -c "import json; print(json.load(open('$TMP/secrets/ckb-hot.json'))['private_key'])")"
! docker history --no-trunc "$IMAGE" | grep -q "$CKB_HEX" || fail "private key in image history"
! grep -RE 'private_key.*0x[0-9a-fA-F]{32,}' "$ROOT/compose.yaml" "$ROOT/compose.dual-asset.yaml" "$ROOT/.env.example" "$ROOT/Dockerfile" \
  || fail "hardcoded key material in sample files"
echo "Image + sample hygiene OK: no keys, DBs or stub artifacts in image"

echo
echo "PASS: dual-asset container acceptance completed ($IMAGE, project $PROJECT)."
