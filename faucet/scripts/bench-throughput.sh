#!/usr/bin/env bash
# Repeatable offline concurrency / throughput / multi-instance benchmark.
#
# Uses ONLY loopback 127.0.0.1, temporary isolated SQLite databases and
# synthetic 0600 keys + the loopback pudge_stub JSON-RPC/indexer.
# Never touches a real Pudge node, real wallet, network drive or existing DB.
#
# Usage (from repo root or faucet/):
#   bash faucet/scripts/bench-throughput.sh [--evidence-out PATH]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
EVIDENCE_OUT="${ROOT}/../evidence/task-a45e186580-local-bench.json"
if [ "${1:-}" = "--evidence-out" ]; then
  EVIDENCE_OUT="${2:?--evidence-out needs a path}"
elif [ $# -gt 0 ]; then
  echo "Usage: $0 [--evidence-out PATH]" >&2
  exit 2
fi

# The benchmark exercises both the explicit local-mock HTTP scenarios and the
# real-mode loopback stub scenarios, so it opts into `--features local-mock`.
cargo build --offline --locked --release --features local-mock --manifest-path "$ROOT/Cargo.toml" \
  --bin faucet --example pudge_stub
python3 "$ROOT/scripts/bench_throughput.py" --out "$EVIDENCE_OUT"
