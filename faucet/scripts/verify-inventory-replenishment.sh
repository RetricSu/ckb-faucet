#!/usr/bin/env bash
# Repeatable offline inventory + same-wallet manual replenishment drill.
#
# Scope & safety boundary:
#   * Uses ONLY synthetic 0600 keys, a temporary isolated SQLite DB and a
#     loopback-only stub Pudge node/indexer (examples/pudge_stub.rs).
#   * Runs the REAL `faucet` binary (dual-asset real mode) and the read-only
#     `inventory_snapshot` CLI against 127.0.0.1 — no real chain, wallet,
#     funds, deployment or production permissions are touched.
#   * Any real transfer broadcast is explicitly OUT of scope (left for a
#     separately authorized operation).
#
# Usage (from repo root or faucet/):
#   bash faucet/scripts/verify-inventory-replenishment.sh [--evidence-out PATH]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
EVIDENCE_OUT=""
if [ "${1:-}" = "--evidence-out" ]; then
  EVIDENCE_OUT="${2:?--evidence-out needs a path}"
elif [ $# -gt 0 ]; then
  echo "Usage: $0 [--evidence-out PATH]" >&2
  exit 2
fi

TMP="$(mktemp -d "${TMPDIR:-/tmp}/faucet-inventory-drill.XXXXXX")"
free_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}
STUB_PORT="$(free_port)"
FAUCET_PORT="$(free_port)"
while [ "$FAUCET_PORT" = "$STUB_PORT" ]; do FAUCET_PORT="$(free_port)"; done

FAUCET_PID=""
STUB_PID=""
cleanup() {
  local code=$?
  trap - EXIT INT TERM
  if [ -n "$FAUCET_PID" ]; then kill "$FAUCET_PID" 2>/dev/null || true; wait "$FAUCET_PID" 2>/dev/null || true; fi
  if [ -n "$STUB_PID" ]; then kill "$STUB_PID" 2>/dev/null || true; wait "$STUB_PID" 2>/dev/null || true; fi
  if [ "${KEEP_FAILED:-0}" = "1" ] && [ "$code" -ne 0 ]; then
    echo "Keeping failed drill workspace: $TMP" >&2
  else
    rm -rf "$TMP"
  fi
  exit "$code"
}
trap cleanup EXIT INT TERM

step() { echo; echo "===== $* ====="; }
fail() { echo "FAIL: $*" >&2; exit 1; }

snapshot() {
  local label="$1"
  "$ROOT/target/debug/examples/inventory_snapshot" \
    --db "$TMP/faucet-drill.db" --asset all \
    --secrets "$TMP/secrets/ckb-hot.json" --cwbtc-secrets "$TMP/secrets/cwbtc-hot.json" \
    --rpc "http://127.0.0.1:${STUB_PORT}" --indexer "http://127.0.0.1:${STUB_PORT}" \
    --json > "$TMP/${label}.json"
  cp "$TMP/${label}.json" "$TMP/${label}.pretty.json"
  python3 - "$TMP/${label}.json" "$label" <<'EOF'
import json, sys
doc = json.load(open(sys.argv[1]))
for r in doc["reports"]:
    print(f"[{sys.argv[2]}] {r['asset']}: queued={r['queued_claims']} avail_cells={len(r['available_cells'])} "
          f"avail_ckb={r['available_capacity_ckb']} avail_cwbtc={r['available_token_cwbtc']} "
          f"in_flight_cells={r['in_flight_cells']} max_fundable={r['max_fundable_queued_claims']} "
          f"stop={r['stop_reasons']}")
EOF
}

stub_control() {
  curl -fsS -X POST "http://127.0.0.1:${STUB_PORT}/__control" -H 'content-type: application/json' -d "$1" >/dev/null
}

get_claim() {
  curl -fsS "http://127.0.0.1:${FAUCET_PORT}/api/claims/$1"
}

wait_status() {
  local id="$1" want="$2" body=""
  for _ in $(seq 1 40); do
    body="$(get_claim "$id")"
    if [ "$(echo "$body" | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')" = "$want" ]; then
      echo "$body"
      return 0
    fi
    sleep 0.25
  done
  echo "$body"
  fail "claim $id did not reach $want"
}

wait_queued_stable() {
  local id="$1"
  for _ in $(seq 1 6); do
    local body
    body="$(get_claim "$id")"
    [ "$(echo "$body" | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')" = "queued" ] || fail "claim $id left queued: $body"
    sleep 0.25
  done
  echo "claim $id stayed queued across repeated ticks"
}

start_faucet() {
  "$ROOT/target/debug/faucet" \
    --real-ckb --real-cwbtc \
    --db "$TMP/faucet-drill.db" --addr "127.0.0.1:${FAUCET_PORT}" \
    --pudge-secrets "$TMP/secrets/ckb-hot.json" --pudge-cwbtc-secrets "$TMP/secrets/cwbtc-hot.json" \
    --pudge-rpc "http://127.0.0.1:${STUB_PORT}" --pudge-indexer "http://127.0.0.1:${STUB_PORT}" \
    --sender-poll-ms 200 > "$TMP/faucet.log" 2>&1 &
  FAUCET_PID=$!
  for _ in $(seq 1 40); do
    curl -fsS "http://127.0.0.1:${FAUCET_PORT}/healthz" >/dev/null 2>&1 && return 0
    sleep 0.25
  done
  cat "$TMP/faucet.log" >&2
  fail "faucet did not become healthy"
}

stop_faucet() {
  if [ -n "$FAUCET_PID" ]; then
    kill "$FAUCET_PID" 2>/dev/null || true
    wait "$FAUCET_PID" 2>/dev/null || true
    FAUCET_PID=""
  fi
}

step "1/8 Offline locked Rust tests + build faucet (real-only), stub and read-only snapshot CLI"
cargo test --offline --locked --manifest-path "$ROOT/Cargo.toml"
cargo build --offline --locked --features local-mock --manifest-path "$ROOT/Cargo.toml" --example pudge_stub
cargo build --offline --locked --manifest-path "$ROOT/Cargo.toml" --bin faucet --example inventory_snapshot

step "2/8 Generate synthetic 0600 keys + start loopback stub (port $STUB_PORT)"
ADDRESSES="$("$ROOT/target/debug/examples/pudge_stub" --gen-synthetic-keys "$TMP/secrets")"
CKB_ADDR="$(echo "$ADDRESSES" | sed -n '1p')"
CWBTC_ADDR="$(echo "$ADDRESSES" | sed -n '2p')"
# Distinct synthetic recipient (not either hot wallet), so payouts leave the wallet.
RECIPIENT_ADDR="ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz"
for f in ckb-hot.json cwbtc-hot.json; do
  MODE="$(stat -f '%Lp' "$TMP/secrets/$f" 2>/dev/null || stat -c '%a' "$TMP/secrets/$f")"
  [ "$MODE" = "600" ] || fail "synthetic key $f mode=$MODE, expected 600"
done
"$ROOT/target/debug/examples/pudge_stub" --addr "127.0.0.1:${STUB_PORT}" \
  --ckb-address "$CKB_ADDR" --cwbtc-address "$CWBTC_ADDR" \
  --ckb-cells 1 --ckb-capacity-ckb 15000 \
  --cwbtc-token-cells 1 --cwbtc-token-amount-base 10000000000 --cwbtc-token-capacity-ckb 200 \
  --cwbtc-plain-cells 1 --cwbtc-plain-capacity-ckb 10000 \
  --no-auto-confirm > "$TMP/stub.log" 2>&1 &
STUB_PID=$!
for _ in $(seq 1 20); do
  curl -fsS "http://127.0.0.1:${STUB_PORT}/__stats" >/dev/null 2>&1 && break
  sleep 0.25
done
curl -fsS "http://127.0.0.1:${STUB_PORT}/__stats" > "$TMP/stats-initial.json"

step "3/8 Start dual-asset real-mode faucet against isolated SQLite + loopback stub"
start_faucet
curl -fsS "http://127.0.0.1:${FAUCET_PORT}/api/config"
echo
# Refuse to treat a read-only snapshot of a missing DB as valid.
if "$ROOT/target/debug/examples/inventory_snapshot" --db "$TMP/nonexistent.db" --asset ckb \
    --secrets "$TMP/secrets/ckb-hot.json" --rpc "http://127.0.0.1:${STUB_PORT}" --json >/dev/null 2>&1; then
  fail "inventory_snapshot must refuse a missing DB instead of creating it"
fi
[ ! -e "$TMP/nonexistent.db" ] || fail "inventory_snapshot created a missing DB"

step "4/8 Drain initial inventory into in-flight batch 1 (CKB) and batch 2 (cWBTC)"
CKB1="$(curl -fsS -X POST "http://127.0.0.1:${FAUCET_PORT}/api/claims" -H 'content-type: application/json' \
  -d "{\"asset\":\"ckb\",\"address\":\"${RECIPIENT_ADDR}\",\"amount\":10000,\"request_id\":\"drill-ckb-1\"}")"
CW1="$(curl -fsS -X POST "http://127.0.0.1:${FAUCET_PORT}/api/claims" -H 'content-type: application/json' \
  -d "{\"asset\":\"cwbtc\",\"address\":\"${RECIPIENT_ADDR}\",\"amount\":100,\"request_id\":\"drill-cw-1\"}")"
CKB1_ID="$(echo "$CKB1" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')"
CW1_ID="$(echo "$CW1" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')"
CKB1_B="$(wait_status "$CKB1_ID" broadcast)"
CW1_B="$(wait_status "$CW1_ID" broadcast)"
echo "CKB batch 1 -> $CKB1_B"
echo "cWBTC batch 1 -> $CW1_B"
snapshot "s1-after-first-batch"

step "5/8 Queue second-wave claims with zero unoccupied inventory + lagging index"
CKB2="$(curl -fsS -X POST "http://127.0.0.1:${FAUCET_PORT}/api/claims" -H 'content-type: application/json' \
  -d "{\"asset\":\"ckb\",\"address\":\"${RECIPIENT_ADDR}\",\"amount\":10000,\"request_id\":\"drill-ckb-2\"}")"
CKB2_ID="$(echo "$CKB2" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')"
# Default 60s per-IP cooldown for cWBTC is still enforced on loopback:
CW_COOLDOWN_CODE="$(curl -sS -o "$TMP/cooldown.json" -w '%{http_code}' -X POST "http://127.0.0.1:${FAUCET_PORT}/api/claims" \
  -H 'content-type: application/json' \
  -d "{\"asset\":\"cwbtc\",\"address\":\"${RECIPIENT_ADDR}\",\"amount\":100,\"request_id\":\"drill-cw-cooldown\"}")"
[ "$CW_COOLDOWN_CODE" = "429" ] || fail "expected 429 cWBTC IP cooldown, got $CW_COOLDOWN_CODE"
echo "Immediate second cWBTC POST -> HTTP $CW_COOLDOWN_CODE (default 60s IP cooldown intact)"
# Seed an older queued cWBTC claim directly in the ISOLATED drill DB so the
# inventory drill does not sleep 60s on the intake cooldown (test-only fixture).
python3 - "$TMP/faucet-drill.db" <<'EOF'
import sqlite3, sys, time
conn = sqlite3.connect(sys.argv[1])
conn.execute(
    "INSERT INTO claims (asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, amount_base, source_ip, status, created_at) "
    "VALUES ('cwbtc', 'drill-cw-2', 'ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz', "
    "x'9bd7e06f3ecf4be0f2fcd2188b23f1b9fcc88e5d4b65a8637b17723bbda3cce8', 1, x'3333333333333333333333333333333333333333', "
    "10000000000, '192.0.2.99', 'queued', ?)",
    (int(time.time()) - 120,),
)
conn.commit()
EOF
CW2_ID="$(python3 -c "import sqlite3; print(sqlite3.connect('$TMP/faucet-drill.db').execute(\"SELECT id FROM claims WHERE request_id='drill-cw-2'\").fetchone()[0])")"

wait_queued_stable "$CKB2_ID"
wait_queued_stable "$CW2_ID"
stub_control '{"indexer_lag": true}'
sleep 0.5
# Even while the lagging indexer keeps serving batch 1's spent inputs as live,
# the sender must not reuse them.
wait_queued_stable "$CKB2_ID"
wait_queued_stable "$CW2_ID"
STATS_SHORTAGE="$(curl -fsS "http://127.0.0.1:${STUB_PORT}/__stats")"
[ "$(echo "$STATS_SHORTAGE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["send_calls"])')" = "2" ] \
  || fail "send_calls changed while inventory was exhausted"
snapshot "s2-shortage-lagging-index"

step "6/8 Replenish the SAME hot wallets (sender paused for quiescent check, then resumed)"
stop_faucet
stub_control '{"replenish": {"wallet": "ckb", "cells": [{"capacity_ckb": 20000}]}}'
stub_control '{"replenish": {"wallet": "cwbtc", "cells": [{"capacity_ckb": 200, "token_base": 10000000000}, {"capacity_ckb": 2000}]}}'
snapshot "s3-replenished-indexer-still-lagging"
stub_control '{"indexer_lag": false, "auto_confirm": false}'
sleep 0.3
snapshot "s4-replenished-indexer-caught-up"
start_faucet

step "7/8 Verify recovery of disbursement, no in-flight reuse, no duplicate send"
CKB2_B="$(wait_status "$CKB2_ID" broadcast)"
CW2_B="$(wait_status "$CW2_ID" broadcast)"
STATS_BROADCAST="$(curl -fsS "http://127.0.0.1:${STUB_PORT}/__stats")"
[ "$(echo "$STATS_BROADCAST" | python3 -c 'import json,sys; print(json.load(sys.stdin)["send_calls"])')" = "4" ] \
  || fail "expected 4 sends after replenishment"
stub_control '{"auto_confirm": true}'
CKB2_DONE="$(wait_status "$CKB2_ID" confirmed)"
CW2_DONE="$(wait_status "$CW2_ID" confirmed)"
echo "CKB claim 2 -> $CKB2_DONE"
echo "cWBTC claim 2 -> $CW2_DONE"
sleep 0.6
STATS_FINAL="$(curl -fsS "http://127.0.0.1:${STUB_PORT}/__stats")"
snapshot "s5-after-replenishment-confirmed"

step "8/8 Restart faucet on same isolated DB and verify zero duplicate broadcast"
stop_faucet
start_faucet
AFTER_RESTART="$(get_claim "$CKB2_ID")"
[ "$AFTER_RESTART" = "$CKB2_DONE" ] || fail "claim changed across restart: $AFTER_RESTART"
STATS_RESTART="$(curl -fsS "http://127.0.0.1:${STUB_PORT}/__stats")"

python3 - "$TMP" "$CKB1_B" "$CW1_B" "$CKB2_DONE" "$CW2_DONE" "$TMP/stats-initial.json" "$STATS_SHORTAGE" "$STATS_FINAL" "$STATS_RESTART" "$EVIDENCE_OUT" <<'EOF'
import json, os, sys
tmp, ckb1, cw1, ckb2, cw2 = sys.argv[1], *map(json.loads, sys.argv[2:6])
stats_init = json.load(open(sys.argv[6]))
stats_short, stats_final, stats_restart = map(json.loads, sys.argv[7:10])
evidence_out = sys.argv[10]

assert stats_init["send_calls"] == 0
assert stats_short["send_calls"] == 2, stats_short
assert stats_final["send_calls"] == 4, stats_final
assert stats_restart["send_calls"] == 4, stats_restart
assert stats_restart["transactions"] == stats_final["transactions"]

txs = {t["tx_hash"]: t for t in stats_final["transactions"]}
assert len(txs) == 4
for row in (ckb1, cw1, ckb2, cw2):
    tx = txs[row["tx_hash"]]
    assert 0 < tx["fee_shannons"] <= 1_000_000, ("fee cap 0.01 CKB", tx)
    if tx["kind"] == "cwbtc":
        assert tx["input_token_base"] == tx["output_token_base"], ("token conservation", tx)

def snap(name):
    return json.load(open(os.path.join(tmp, name + ".json")))["reports"]

s1, s2, s3_lag, s4, s5 = [snap(f"s{i}-{suffix}") for i, suffix in [
    (1, "after-first-batch"), (2, "shortage-lagging-index"),
    (3, "replenished-indexer-still-lagging"), (4, "replenished-indexer-caught-up"),
    (5, "after-replenishment-confirmed")]]

# S1: caught-up index hides spent inputs; exact token + output capacity come from tx_hex.
assert len(s1[0]["available_cells"]) == 0 and s1[0]["in_flight_cells"] == 1
assert s1[0]["in_flight_capacity_unknown_cells"] == 1
assert s1[1]["in_flight_token_base"] == 10_000_000_000
assert s1[1]["in_flight_capacity_unknown_cells"] == 2
# S2: exhausted + lagging index -> zero available, all occupied in-flight.
assert len(s2[0]["available_cells"]) == 0 and s2[0]["in_flight_cells"] == 1
assert len(s2[1]["available_cells"]) == 0 and s2[1]["in_flight_cells"] == 2
# S3: replenished while indexer still lags -> still 0 available until catch-up.
assert len(s3_lag[0]["available_cells"]) == 0 and len(s3_lag[1]["available_cells"]) == 0
# S4: caught up -> only the new cells available; batch 1 inputs still in-flight.
assert len(s4[0]["available_cells"]) == 1 and s4[0]["in_flight_cells"] == 1
assert s4[0]["available_capacity_shannons"] == 20_000 * 100_000_000
assert len(s4[1]["available_cells"]) == 2 and s4[1]["in_flight_cells"] == 2
assert s4[1]["available_token_base"] == 10_000_000_000
assert s4[1]["available_capacity_shannons"] == 2_200 * 100_000_000
assert s4[1]["in_flight_token_base"] == 10_000_000_000
# S5: all confirmed, queue empty, in-flight released, change back in same wallet.
assert s5[0]["queued_claims"] == 0 and s5[0]["in_flight_cells"] == 0
assert s5[1]["queued_claims"] == 0 and s5[1]["in_flight_cells"] == 0
assert len(s5[0]["available_cells"]) == 2  # CKB change outputs from batches 1 and 3
assert len(s5[1]["available_cells"]) == 4  # 2 zero-cWBTC token-change + 2 plain-CKB change outputs
assert s5[1]["available_token_base"] == 0

summary = {
    "drill": "dual-asset-inventory-and-same-wallet-replenishment",
    "read_only_cli": "faucet/examples/inventory_snapshot.rs",
    "scope": "loopback stub + synthetic 0600 keys + isolated SQLite only; no real chain/wallet/broadcast",
    "initial_stub": stats_init,
    "shortage_stub": stats_short,
    "final_stub": stats_final,
    "restart_stub_send_calls": stats_restart["send_calls"],
    "claims": {"ckb_1": ckb1, "cwbtc_1": cw1, "ckb_2": ckb2, "cwbtc_2": cw2},
    "snapshots": {
        "s1_after_first_batch": s1,
        "s2_shortage_lagging_index": s2,
        "s3_replenished_indexer_still_lagging": s3_lag,
        "s4_replenished_indexer_caught_up": s4,
        "s5_after_replenishment_confirmed": s5,
    },
}
if evidence_out:
    os.makedirs(os.path.dirname(os.path.abspath(evidence_out)), exist_ok=True)
    with open(evidence_out, "w") as f:
        json.dump(summary, f, indent=2)
        f.write("\n")
    print(f"Evidence written to {evidence_out}")
print("PASS: all inventory + replenishment invariants verified.")
EOF

echo
echo "PASS: offline inventory replenishment drill completed."
