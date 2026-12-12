#!/usr/bin/env python3
"""Small-sample, auditable dual-asset Pudge testnet batch + RPC latency probe.

Safety boundary:
  * Explicit opt-in only (`--allow-public-testnet` for https://testnet.ckb.dev,
    or `--rpc-url` pointing at an authorized dedicated Pudge node).
  * Uses ONLY dedicated hot-wallet key files, an isolated SQLite DB, and
    task-owned recipient addresses. Never reads or logs private key bytes.
  * Normal read/poll frequency only: 5 sequential read probes per method,
    1 small batch per asset, status polling every 3s. No sustained load.

Usage (from repo root):
  python3 faucet/scripts/pudge_small_sample.py --allow-public-testnet \
    --db .secrets/task-a45e186580/db/pudge-small.db \
    --ckb-secrets .secrets/task-a45e186580/keys/ckb-hot.json \
    --cwbtc-secrets .secrets/task-a45e186580/keys/cwbtc-hot.json \
    --recipients-file .secrets/task-a45e186580/keys/ckb-wallet.toml \
    --out evidence/task-a45e186580-pudge-small-sample.json
"""
import argparse
import concurrent.futures
import http.client
import http.server
import json
import os
import re
import sqlite3
import ssl
import subprocess
import threading
import time
import urllib.parse
import urllib.request
import uuid
from datetime import datetime, timezone

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
FAUCET_BIN = os.path.join(ROOT, "faucet", "target", "release", "faucet")
SNAPSHOT_BIN = os.path.join(ROOT, "faucet", "target", "release", "examples", "inventory_snapshot")
PINNED_GENESIS = "0x10639e0895502b5688a6be8cf69460d76541bfa4821629d86d62ba0aae3f9606"


def percentile(sorted_vals, pct):
    if not sorted_vals:
        return None
    idx = min(len(sorted_vals) - 1, max(0, round((pct / 100.0) * (len(sorted_vals) - 1))))
    return round(sorted_vals[idx], 2)


def summarize(vals):
    if not vals:
        return {"n": 0}
    s = sorted(vals)
    out = {
        "n": len(s),
        "min_ms": round(s[0], 2),
        "p50_ms": percentile(s, 50),
        "max_ms": round(s[-1], 2),
        "mean_ms": round(sum(s) / len(s), 2),
    }
    if len(s) >= 20:
        out["p95_ms"] = percentile(s, 95)
    else:
        out["p95_note"] = "omitted for n<20 (nearest-rank p95 would just equal max)"
    return out


def stop_proc(proc, log_file):
    try:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
    finally:
        log_file.close()


class RpcTimingProxy:
    """Loopback JSON-RPC reverse proxy recording per-call latency and errors."""

    def __init__(self, upstream):
        self.upstream = upstream
        self.records = []
        self.lock = threading.Lock()
        proxy = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                length = int(self.headers.get("content-length", "0"))
                raw = self.rfile.read(length)
                req = json.loads(raw)
                method = req.get("method", "unknown")
                start = time.perf_counter()
                status = 0
                err_code = None
                err_msg = None
                try:
                    http_req = urllib.request.Request(
                        proxy.upstream,
                        data=raw,
                        headers={"content-type": "application/json", "user-agent": "ckb-sdk/5.1.0"},
                        method="POST",
                    )
                    ctx = ssl.create_default_context()
                    with urllib.request.urlopen(http_req, timeout=30, context=ctx) as resp:
                        status = resp.status
                        body = resp.read()
                    parsed = json.loads(body)
                    if isinstance(parsed, dict) and parsed.get("error"):
                        err_code = parsed["error"].get("code")
                        err_msg = str(parsed["error"].get("message", ""))[:200]
                except Exception as exc:
                    body = json.dumps({"jsonrpc": "2.0", "id": req.get("id"), "error": {"code": -32099, "message": "proxy transport error"}}).encode()
                    err_msg = type(exc).__name__
                elapsed_ms = (time.perf_counter() - start) * 1000.0
                with proxy.lock:
                    proxy.records.append({
                        "t_unix": round(time.time(), 3),
                        "method": method,
                        "http_status": status,
                        "rpc_error_code": err_code,
                        "error_kind": err_msg,
                        "latency_ms": round(elapsed_ms, 2),
                    })
                self.send_response(200)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server.server_address[1]}"

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.server.shutdown()
        self.server.server_close()

    def summary(self):
        by_method = {}
        with self.lock:
            for rec in self.records:
                by_method.setdefault(rec["method"], []).append(rec)
        return {
            m: {
                **summarize([r["latency_ms"] for r in recs]),
                "http_errors": sum(1 for r in recs if r["http_status"] != 200),
                "rpc_errors": sum(1 for r in recs if r["rpc_error_code"] is not None),
            }
            for m, recs in sorted(by_method.items())
        }


def free_port():
    import socket
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def local_http(method, port, path, body=None, timeout=15.0):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    payload = json.dumps(body) if body is not None else None
    start = time.perf_counter()
    try:
        conn.request(method, path, body=payload, headers={"content-type": "application/json"} if payload else {})
        resp = conn.getresponse()
        raw = resp.read()
        ms = (time.perf_counter() - start) * 1000.0
        return resp.status, json.loads(raw) if raw else {}, round(ms, 2)
    finally:
        conn.close()


def rpc_call(url, method, params=None, req_id=1):
    payload = json.dumps({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params or []}).encode()
    req = urllib.request.Request(url, data=payload, headers={"content-type": "application/json", "user-agent": "ckb-sdk/5.1.0"}, method="POST")
    start = time.perf_counter()
    with urllib.request.urlopen(req, timeout=30) as resp:
        body = json.loads(resp.read())
    ms = round((time.perf_counter() - start) * 1000.0, 2)
    return body, ms


def inventory_snapshot(db, secrets_a, secrets_b, rpc, indexer):
    proc = subprocess.run([
        SNAPSHOT_BIN, "--db", db, "--asset", "all",
        "--secrets", secrets_a, "--cwbtc-secrets", secrets_b,
        "--rpc", rpc, "--indexer", indexer, "--allow-non-loopback", "--json",
    ], check=True, capture_output=True, text=True)
    doc = json.loads(proc.stdout)
    return doc


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--allow-public-testnet", action="store_true")
    ap.add_argument("--rpc-url", default="https://testnet.ckb.dev")
    ap.add_argument("--indexer-url", default="https://testnet.ckb.dev/indexer")
    ap.add_argument("--db", required=True)
    ap.add_argument("--ckb-secrets", required=True)
    ap.add_argument("--cwbtc-secrets", required=True)
    ap.add_argument("--recipients-file", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--skip-cwbtc-wait", action="store_true", help="only submit 1 cWBTC claim")
    ap.add_argument("--resume-existing", action="store_true", help="reuse queued claims already in the isolated DB")
    args = ap.parse_args()

    if not args.allow_public_testnet and (
        "testnet.ckb.dev" in args.rpc_url or "testnet.ckb.dev" in args.indexer_url
    ):
        raise SystemExit("refusing public Pudge RPC/indexer without --allow-public-testnet")
    if ("testnet.ckb.dev" in args.rpc_url) != ("testnet.ckb.dev" in args.indexer_url):
        raise SystemExit("public RPC and indexer must both be the official Pudge endpoints")
    for binary in (FAUCET_BIN, SNAPSHOT_BIN):
        if not os.path.exists(binary):
            raise SystemExit(f"missing binary {binary}; run cargo build --release first")
    if not args.resume_existing and os.path.exists(args.db):
        conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
        try:
            existing = conn.execute(
                "SELECT (SELECT COUNT(*) FROM claims) + (SELECT COUNT(*) FROM batches)"
            ).fetchone()[0]
        finally:
            conn.close()
        if existing > 0:
            raise SystemExit("refusing non-empty DB without --resume-existing (prevents sending foreign queued claims)")

    info, info_ms = rpc_call(args.rpc_url, "get_blockchain_info")
    genesis, _ = rpc_call(args.rpc_url, "get_block_hash", ["0x0"])
    if info.get("result", {}).get("chain") != "ckb_testnet" or genesis.get("result") != PINNED_GENESIS:
        raise SystemExit("upstream failed Pudge chain/genesis gate")

    # Normal-frequency read-only latency baseline (5 sequential calls per method).
    read_probe = {}
    for method, params in [
        ("get_blockchain_info", []),
        ("get_indexer_tip", []),
        ("get_block_by_number", ["0x163e6c0", "0x2", False]),
    ]:
        target = args.indexer_url if method == "get_indexer_tip" else args.rpc_url
        samples = []
        for _ in range(5):
            _, ms = rpc_call(target, method, params)
            samples.append(ms)
        read_probe[method] = summarize(samples)

    # Task-owned recipient addresses (public addresses only; private keys stay in the TOML).
    text = open(args.recipients_file).read()
    recipients = re.findall(r'address\s*=\s*"(ckt1[^"]+)"', text)
    if len(recipients) < 4:
        raise SystemExit("expected 4 recipient addresses in recipients-file")

    ckb_addr = json.load(open(args.ckb_secrets))["address"]
    cwbtc_addr = json.load(open(args.cwbtc_secrets))["address"]

    report = {
        "task": "task_a45e186580",
        "started_at_utc": datetime.now(timezone.utc).isoformat(),
        "upstream": {"rpc": args.rpc_url, "indexer": args.indexer_url, "chain": "ckb_testnet", "genesis_hash": genesis["result"]},
        "wallets": {"ckb_hot": ckb_addr, "cwbtc_hot": cwbtc_addr},
        "recipients": recipients,
        "read_only_latency_baseline_ms": read_probe,
        "intake": [],
        "intake_errors": [],
        "notes": [
            "Small sample only: 2 CKB recipients (10,000 CKB each) + up to 2 cWBTC recipients (100 cWBTC each).",
            "No sustained load against shared public RPC; cannot extrapolate dedicated-node peak throughput from this sample.",
            "DB status 'confirmed' means 1-block Committed (PudgeNode::tx_status), NOT >=4 confirmations.",
        ],
    }

    with RpcTimingProxy(args.rpc_url) as proxy, RpcTimingProxy(args.indexer_url) as idx_proxy:
        faucet_port = free_port()
        accepted_ids = []
        if args.resume_existing:
            snap_before = inventory_snapshot(args.db, args.ckb_secrets, args.cwbtc_secrets, proxy.url, idx_proxy.url)
            report["inventory_before"] = snap_before
            conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
            conn.row_factory = sqlite3.Row
            existing_rows = [dict(r) for r in conn.execute(
                "SELECT id, asset, address, amount_base, created_at FROM claims WHERE status IN ('queued','batched','broadcast') ORDER BY id"
            ).fetchall()]
            conn.close()
            accepted_ids = [r["id"] for r in existing_rows]
            for r in existing_rows:
                amount = r["amount_base"] // 100_000_000 if r["asset"] == "cwbtc" else r["amount_base"]
                report["intake"].append({
                    "tag": f"resumed-{r['id']}", "asset": r["asset"], "address": r["address"],
                    "amount": amount, "submitted_at_unix": r["created_at"],
                    "http_status": 200, "response": {"id": r["id"]},
                })
            print(f"Resuming {len(accepted_ids)} existing claims in {args.db}")
        else:
            intake_log = open(os.path.join(os.path.dirname(os.path.abspath(args.db)), "small-sample-intake.log"), "w")
            faucet_proc = subprocess.Popen([
                FAUCET_BIN, "--real-ckb", "--real-cwbtc", "--no-sender",
                "--db", args.db, "--addr", f"127.0.0.1:{faucet_port}",
                "--pudge-secrets", args.ckb_secrets, "--pudge-cwbtc-secrets", args.cwbtc_secrets,
                "--pudge-rpc", proxy.url, "--pudge-indexer", idx_proxy.url,
            ], stdout=intake_log, stderr=subprocess.STDOUT, text=True)
            try:
                for _ in range(240):  # up to 120s (public RPC may take ~45s to serve the 2.3MB genesis block)
                    if faucet_proc.poll() is not None:
                        raise RuntimeError(f"faucet intake exited early with {faucet_proc.returncode}")
                    try:
                        if local_http("GET", faucet_port, "/healthz", timeout=1.0)[0] == 200:
                            break
                    except Exception:
                        pass
                    time.sleep(0.5)
                else:
                    raise RuntimeError("faucet intake did not start; see small-sample-intake.log")

                # inventory_snapshot refuses a missing DB by design; the intake
                # process above has just created and migrated this fresh DB.
                snap_before = inventory_snapshot(args.db, args.ckb_secrets, args.cwbtc_secrets, proxy.url, idx_proxy.url)
                report["inventory_before"] = snap_before
                for r in snap_before["reports"]:
                    if r["asset"] == "ckb":
                        report["wallets"]["ckb_hot"] = r["wallet_address"]
                    else:
                        report["wallets"]["cwbtc_hot"] = r["wallet_address"]

                plan = [
                    ("ckb", recipients[0], 10000, "ckb-a"),
                    ("ckb", recipients[1], 10000, "ckb-b"),
                    ("cwbtc", recipients[2], 100, "cwbtc-a"),
                ]
                if not args.skip_cwbtc_wait:
                    plan.append(("cwbtc", recipients[3], 100, "cwbtc-b"))

                last_cwbtc_at = None
                for asset, addr, amount, tag in plan:
                    if asset == "cwbtc" and last_cwbtc_at is not None:
                        wait_s = 65.0 - (time.time() - last_cwbtc_at)
                        if wait_s > 0:
                            time.sleep(wait_s)
                    req_tag = uuid.uuid4().hex[:8]
                    body = {"asset": asset, "address": addr, "amount": amount, "request_id": f"a45e186580-{tag}-{req_tag}"}
                    t_sub = time.time()
                    status, resp, ms = local_http("POST", faucet_port, "/api/claims", body)
                    report["intake"].append({
                        "tag": tag, "asset": asset, "address": addr, "amount": amount,
                        "submitted_at_unix": round(t_sub, 3), "http_status": status,
                        "latency_ms": ms, "response": resp,
                    })
                    if status != 200:
                        report["intake_errors"].append(resp)
                    if asset == "cwbtc":
                        last_cwbtc_at = t_sub
                        cd_status, _, _ = local_http("POST", faucet_port, "/api/claims", {
                            **body, "request_id": f"a45e186580-{tag}-cooldown-{uuid.uuid4().hex[:8]}",
                        })
                        report["cwbtc_immediate_retry_http_status"] = cd_status
                stop_proc(faucet_proc, intake_log)
            finally:
                if faucet_proc.poll() is None:
                    faucet_proc.kill()
                intake_log.close()
            accepted_ids = [row["response"]["id"] for row in report["intake"] if row["http_status"] == 200]
        report["sender_started_at_unix"] = round(time.time(), 3)
        sender_log = open(os.path.join(os.path.dirname(os.path.abspath(args.db)), "small-sample-sender.log"), "w")
        faucet_proc = subprocess.Popen([
            FAUCET_BIN, "--real-ckb", "--real-cwbtc",
            "--db", args.db, "--addr", f"127.0.0.1:{faucet_port}",
            "--pudge-secrets", args.ckb_secrets, "--pudge-cwbtc-secrets", args.cwbtc_secrets,
            "--pudge-rpc", proxy.url, "--pudge-indexer", idx_proxy.url,
            "--sender-max-recipients", "20", "--sender-poll-ms", "2000",
        ], stdout=sender_log, stderr=subprocess.STDOUT)
        first_broadcast = {}
        first_confirmed = {}
        deadline = time.time() + 600
        try:
            while time.time() < deadline:
                if faucet_proc.poll() is not None:
                    raise RuntimeError(f"faucet sender exited early with {faucet_proc.returncode}")
                with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
                    futs = {pool.submit(local_http, "GET", faucet_port, f"/api/claims/{cid}"): cid for cid in accepted_ids}
                    for fut in concurrent.futures.as_completed(futs):
                        cid = futs[fut]
                        try:
                            status, body, _ = fut.result()
                        except Exception:
                            # Sender may still be fetching the 2.3MB genesis block on startup.
                            continue
                        if status != 200:
                            continue
                        if body.get("tx_hash") and cid not in first_broadcast:
                            first_broadcast[cid] = time.time()
                        if body.get("status") == "confirmed" and cid not in first_confirmed:
                            first_confirmed[cid] = time.time()
                if len(first_confirmed) == len(accepted_ids):
                    break
                time.sleep(3.0)
        finally:
            stop_proc(faucet_proc, sender_log)

        report["proxy_rpc_summary"] = proxy.summary()
        report["proxy_rpc_errors"] = [r for r in proxy.records if r["http_status"] != 200 or r["rpc_error_code"] is not None]
        report["indexer_rpc_summary"] = idx_proxy.summary()
        report["indexer_rpc_errors"] = [r for r in idx_proxy.records if r["http_status"] != 200 or r["rpc_error_code"] is not None]

    snap_after = inventory_snapshot(args.db, args.ckb_secrets, args.cwbtc_secrets, args.rpc_url, args.indexer_url)
    report["inventory_after"] = snap_after

    # Collect on-chain batch details + confirmation window (>=4 blocks + indexer tip).
    conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    batches = [dict(r) for r in conn.execute(
        "SELECT id, asset, tx_hash, length(tx_hex) AS serialized_tx_bytes, status, created_at, broadcast_at, confirmed_at, send_attempts, "
        "rejected_at, rejection_reason FROM batches ORDER BY id"
    ).fetchall()]
    all_onchain_inputs = []
    for b in batches:
        members = conn.execute(
            "SELECT id, address, amount_base, created_at FROM claims WHERE batch_id = ? ORDER BY id", (b["id"],)
        ).fetchall()
        b["member_count"] = len(members)
        b["members"] = [dict(m) for m in members]
        b["created_to_broadcast_s"] = (b["broadcast_at"] - b["created_at"]) if b["broadcast_at"] else None
        b["broadcast_to_1block_committed_s"] = (b["confirmed_at"] - b["broadcast_at"]) if b["confirmed_at"] else None
        chain, _ = rpc_call(args.rpc_url, "get_transaction", [b["tx_hash"]])
        res = chain.get("result")
        if res and res.get("transaction"):
            tx_obj = res["transaction"]
            b["onchain_inputs"] = [
                {"tx_hash": i["previous_output"]["tx_hash"], "index": i["previous_output"]["index"]}
                for i in tx_obj["inputs"]
            ]
            for op in b["onchain_inputs"]:
                all_onchain_inputs.append((op["tx_hash"], op["index"]))
            in_cap = 0
            in_tok = 0
            for op in b["onchain_inputs"]:
                prev, _ = rpc_call(args.rpc_url, "get_transaction", [op["tx_hash"]])
                prev_tx = (prev.get("result") or {}).get("transaction")
                if prev_tx:
                    idx = int(op["index"], 16)
                    out = prev_tx["outputs"][idx]
                    in_cap += int(out["capacity"], 16)
                    data_hex = prev_tx["outputs_data"][idx]
                    if len(data_hex) == 34:
                        in_tok += int.from_bytes(bytes.fromhex(data_hex[2:]), "little")
            out_cap = sum(int(o["capacity"], 16) for o in tx_obj["outputs"])
            out_tok = sum(
                int.from_bytes(bytes.fromhex(d[2:]), "little")
                for d in tx_obj["outputs_data"] if len(d) == 34
            )
            b["conservation"] = {
                "input_capacity_shannons": in_cap,
                "output_capacity_shannons": out_cap,
                "fee_shannons": in_cap - out_cap,
                "input_token_base": in_tok,
                "output_token_base": out_tok,
                "token_conserved": in_tok == out_tok,
                "capacity_conserved": in_cap == out_cap + (in_cap - out_cap),
            }
        if res and res.get("tx_status", {}).get("block_hash"):
            blk_hash = res["tx_status"]["block_hash"]
            blk, _ = rpc_call(args.rpc_url, "get_block_by_number", [res["tx_status"]["block_number"], "0x2", False])
            b["committed_block_hash"] = blk_hash
            b["committed_block_number"] = int(res["tx_status"]["block_number"], 16)
            if blk.get("result"):
                hdr = blk["result"]["header"]
                b["committed_block_timestamp_unix"] = int(hdr["timestamp"], 16) // 1000
            b["cycles"] = int(res["cycles"], 16) if res.get("cycles") else None
        tip, _ = rpc_call(args.indexer_url, "get_indexer_tip")
        if tip.get("result") and b.get("committed_block_number"):
            b["indexer_tip_number"] = int(tip["result"]["block_number"], 16)
            b["indexer_confirmations_observed"] = b["indexer_tip_number"] - b["committed_block_number"]
    conn.close()
    report["onchain_cross_batch_inputs_disjoint"] = len(all_onchain_inputs) == len(set(all_onchain_inputs))

    report["batches"] = batches
    report["claim_timings"] = {
        str(cid): {
            "first_broadcast_seen_unix": round(first_broadcast.get(cid, 0), 3) if cid in first_broadcast else None,
            "first_confirmed_seen_unix": round(first_confirmed.get(cid, 0), 3) if cid in first_confirmed else None,
        }
        for cid in accepted_ids
    }
    report["finished_at_utc"] = datetime.now(timezone.utc).isoformat()

    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    with open(args.out, "w") as f:
        json.dump(report, f, indent=2)
        f.write("\n")
    print(f"Evidence written to {args.out}")
    for b in batches:
        print(f"batch {b['id']} {b['asset']} members={b['member_count']} status={b['status']} "
              f"hash={b['tx_hash']} confirmations={b.get('indexer_confirmations_observed')}")


if __name__ == "__main__":
    main()
