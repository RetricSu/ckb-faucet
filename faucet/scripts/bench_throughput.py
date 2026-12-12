#!/usr/bin/env python3
"""Repeatable loopback throughput & multi-instance boundary benchmark.

Scope & safety boundary:
  * Uses ONLY 127.0.0.1, temporary isolated SQLite databases and synthetic
    0600 keys + the loopback `pudge_stub` JSON-RPC/indexer.
  * Never touches a real Pudge node, real wallet, network drive or existing DB.
  * Spawns and cleans up only its own child processes.

Usage (from repo root, after building release binaries):
  python3 faucet/scripts/bench_throughput.py --out evidence/task-a45e186580-local-bench.json
"""
import argparse
import concurrent.futures
import http.client
import json
import os
import platform
import shutil
import sqlite3
import statistics
import subprocess
import tempfile
import time
from datetime import datetime, timezone

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
FAUCET_BIN = os.path.join(ROOT, "faucet", "target", "release", "faucet")
STUB_BIN = os.path.join(ROOT, "faucet", "target", "release", "examples", "pudge_stub")
RECIPIENT_ADDR = "ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz"
# Matches the synthetic recipient lock above (short address: 0x01 0x00 + 20B args).
RECIPIENT_CODE_HASH = bytes.fromhex("9bd7e06f3ecf4be0f2fcd2188b23f1b9fcc88e5d4b65a8637b17723bbda3cce8")
RECIPIENT_ARGS = bytes.fromhex("abababababababababababababababababababab")

_BECH32_CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"


def ckb_short_address(args20: bytes) -> str:
    """Encode a standard Pudge short secp256k1 address (pure stdlib bech32)."""
    data_bytes = b"\x01\x00" + args20
    acc = 0
    bits = 0
    data = []
    for b in data_bytes:
        acc = (acc << 8) | b
        bits += 8
        while bits >= 5:
            bits -= 5
            data.append((acc >> bits) & 31)
    if bits:
        data.append((acc << (5 - bits)) & 31)
    values = [ord(c) >> 5 for c in "ckt"] + [0] + [ord(c) & 31 for c in "ckt"] + data + [0] * 6
    chk = 1
    for v in values:
        top = chk >> 25
        chk = ((chk & 0x1FFFFFF) << 5) ^ v
        for i, g in enumerate([0x3B6A57B2, 0x26508E6D, 0x1EA119FA, 0x3D4233DD, 0x2A1462B3]):
            if (top >> i) & 1:
                chk ^= g
    mod = chk ^ 1
    checksum = [(mod >> (5 * (5 - i))) & 31 for i in range(6)]
    return "ckt1" + "".join(_BECH32_CHARSET[d] for d in data + checksum)


def unique_recipient(i: int) -> str:
    return ckb_short_address(i.to_bytes(4, "big") + b"\x00" * 16)


def free_port():
    import socket
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_req(method, port, path, body=None, timeout=15.0):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    payload = json.dumps(body) if body is not None else None
    headers = {"content-type": "application/json"} if payload is not None else {}
    start = time.perf_counter()
    try:
        conn.request(method, path, body=payload, headers=headers)
        resp = conn.getresponse()
        raw = resp.read()
        elapsed_ms = (time.perf_counter() - start) * 1000.0
        return resp.status, json.loads(raw) if raw else {}, elapsed_ms
    except Exception as exc:  # transport error (counted, never hidden)
        elapsed_ms = (time.perf_counter() - start) * 1000.0
        return 0, {"error": "transport_error", "detail": str(exc)}, elapsed_ms
    finally:
        conn.close()


def wait_health(port, proc, timeout=10.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"process on port {port} exited early with {proc.returncode}")
        status, _, _ = http_req("GET", port, "/healthz", timeout=1.0)
        if status == 200:
            return
        time.sleep(0.05)
    raise RuntimeError(f"process on port {port} did not become healthy")


def wait_stub(port, proc, timeout=10.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if proc.poll() is not None:
            raise RuntimeError("pudge_stub exited early")
        status, _, _ = http_req("GET", port, "/__stats", timeout=1.0)
        if status == 200:
            return
        time.sleep(0.05)
    raise RuntimeError("pudge_stub did not start")


def percentile(sorted_vals, pct):
    if not sorted_vals:
        return None
    idx = min(len(sorted_vals) - 1, max(0, round((pct / 100.0) * (len(sorted_vals) - 1))))
    return round(sorted_vals[idx], 3)


def summarize_ms(vals):
    if not vals:
        return {"n": 0}
    ordered = sorted(vals)
    return {
        "n": len(ordered),
        "min": round(ordered[0], 3),
        "p50": percentile(ordered, 50),
        "p95": percentile(ordered, 95),
        "max": round(ordered[-1], 3),
        "mean": round(statistics.mean(ordered), 3),
    }


class ProcessGroup:
    def __init__(self, workdir):
        self.workdir = workdir
        self.procs = []

    def spawn(self, name, argv):
        log_path = os.path.join(self.workdir, f"{name}.log")
        log_file = open(log_path, "w")
        proc = subprocess.Popen(argv, stdout=log_file, stderr=subprocess.STDOUT)
        self.procs.append((name, proc, log_file, log_path))
        return proc

    def stop(self):
        for _, proc, _, _ in self.procs:
            if proc.poll() is None:
                proc.terminate()
        for _, proc, log_file, _ in self.procs:
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            log_file.close()
        logs = {}
        for name, _, _, log_path in self.procs:
            with open(log_path) as f:
                text = f.read()
            logs[name] = {
                "sqlite_busy": text.lower().count("database is locked") + text.upper().count("SQLITE_BUSY"),
                "tick_errors": text.count("faucet sender tick error"),
                "internal_errors": text.count("faucet internal error"),
                "error_lines": [line for line in text.splitlines() if "Error" in line][:3],
            }
        return logs

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.stop()


def db_invariants(db_path):
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    dup_requests = conn.execute(
        "SELECT COUNT(*) FROM (SELECT request_id FROM claims GROUP BY request_id HAVING COUNT(*) > 1)"
    ).fetchone()[0]
    shared_outpoints = conn.execute(
        "SELECT COUNT(*) FROM (SELECT tx_hash, output_index FROM input_occupancies "
        "GROUP BY tx_hash, output_index HAVING COUNT(*) > 1)"
    ).fetchone()[0]
    orphan_members = conn.execute(
        "SELECT COUNT(*) FROM claims WHERE batch_id IS NOT NULL "
        "AND batch_id NOT IN (SELECT id FROM batches)"
    ).fetchone()[0]
    claims_by_status = dict(conn.execute("SELECT status, COUNT(*) FROM claims GROUP BY status").fetchall())
    batches = [dict(r) for r in conn.execute(
        "SELECT b.id, b.asset, b.tx_hash, b.status, b.created_at, b.broadcast_at, b.confirmed_at, "
        "b.send_attempts, b.rejected_at, COUNT(c.id) AS recipients "
        "FROM batches b LEFT JOIN claims c ON c.batch_id = b.id GROUP BY b.id ORDER BY b.id"
    ).fetchall()]
    conn.close()
    return {
        "duplicate_request_ids": dup_requests,
        "shared_outpoints": shared_outpoints,
        "orphan_members": orphan_members,
        "claims_by_status": claims_by_status,
        "batches": batches,
    }


def burst_claims(ports, concurrency, prefix, asset="ckb", amount=10_000):
    def one(i):
        port = ports[i % len(ports)]
        body = {
            "asset": asset,
            "address": unique_recipient(i),
            "amount": amount,
            "request_id": f"{prefix}-{i}",
        }
        return http_req("POST", port, "/api/claims", body)

    start = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as pool:
        results = list(pool.map(one, range(concurrency)))
    wall_s = time.perf_counter() - start
    counts = {"200_new": 0, "200_deduped": 0, "429_quota": 0, "409_conflict": 0, "5xx": 0, "transport": 0}
    accepted_ids = []
    latencies = []
    for status, body, ms in results:
        latencies.append(ms)
        if status == 200 and body.get("deduped") is False:
            counts["200_new"] += 1
            accepted_ids.append(body["id"])
        elif status == 200:
            counts["200_deduped"] += 1
        elif status == 429:
            counts["429_quota"] += 1
        elif status == 409:
            counts["409_conflict"] += 1
        elif status >= 500:
            counts["5xx"] += 1
        else:
            counts["transport"] += 1
    return {
        "concurrency": concurrency,
        "wall_s": round(wall_s, 4),
        "http_rps": round(concurrency / wall_s, 2),
        "accepted_rps": round(counts["200_new"] / wall_s, 2),
        "counts": counts,
        "submit_latency_ms": summarize_ms(latencies),
        "accepted_ids": accepted_ids,
    }


def poll_until(port, claim_ids, want_status, timeout=30.0, interval=0.05):
    """Poll claims concurrently; return per-claim first-seen timestamps."""
    pending = set(claim_ids)
    seen_at = {}
    deadline = time.time() + timeout
    with concurrent.futures.ThreadPoolExecutor(max_workers=min(16, max(1, len(claim_ids)))) as pool:
        while pending and time.time() < deadline:
            batch = list(pending)
            futs = {pool.submit(http_req, "GET", port, f"/api/claims/{cid}", None, 3.0): cid for cid in batch}
            for fut in concurrent.futures.as_completed(futs):
                cid = futs[fut]
                status, body, _ = fut.result()
                if status == 200 and body.get("status") == want_status:
                    seen_at[cid] = time.time()
                    pending.discard(cid)
            if pending:
                time.sleep(interval)
    return seen_at, sorted(pending)


def dedup_probe(port, prefix="dedup"):
    body = {"asset": "ckb", "address": RECIPIENT_ADDR, "amount": 10000, "request_id": f"{prefix}-shared"}
    with concurrent.futures.ThreadPoolExecutor(max_workers=50) as pool:
        results = list(pool.map(lambda _: http_req("POST", port, "/api/claims", body), range(50)))
    new_ids = {b["id"] for s, b, _ in results if s == 200 and not b.get("deduped")}
    deduped = sum(1 for s, b, _ in results if s == 200 and b.get("deduped"))
    conflict_status, _, _ = http_req("POST", port, "/api/claims", {**body, "amount": 100000})
    return {
        "concurrent_retries": 50,
        "fresh_inserts": len(new_ids),
        "deduped_ok": deduped,
        "conflicting_retry_status": conflict_status,
        "ok": len(new_ids) == 1 and deduped == 49 and conflict_status == 409,
    }


def make_faucet_cmd(db, port, secrets, stub_port=None, sender=True, max_recipients=20, confirm_ms=400, poll_ms=100):
    cmd = [
        FAUCET_BIN,
        "--db", db,
        "--addr", f"127.0.0.1:{port}",
        "--sender-max-recipients", str(max_recipients),
        "--sender-poll-ms", str(poll_ms),
    ]
    if not sender:
        cmd.append("--no-sender")
    if stub_port is None:
        cmd += ["--sender-confirm-ms", str(confirm_ms), "--mock-ckb-inputs", "200", "--mock-cwbtc-inputs", "40"]
    else:
        cmd += [
            "--real-ckb", "--real-cwbtc",
            "--pudge-secrets", os.path.join(secrets, "ckb-hot.json"),
            "--pudge-cwbtc-secrets", os.path.join(secrets, "cwbtc-hot.json"),
            "--pudge-rpc", f"http://127.0.0.1:{stub_port}",
            "--pudge-indexer", f"http://127.0.0.1:{stub_port}",
        ]
    return cmd


def gen_keys(secrets_dir):
    subprocess.run([STUB_BIN, "--gen-synthetic-keys", secrets_dir], check=True, stdout=subprocess.DEVNULL)


def scenario_mock_http(concurrencies):
    results = []
    for topo in ("single", "dual-intake"):
        for conc in concurrencies:
            work = tempfile.mkdtemp(prefix=f"faucet-bench-{topo}-{conc}-")
            try:
                ports = [free_port() for _ in range(3)]
                db = os.path.join(work, "bench.db")
                with ProcessGroup(work) as group:
                    if topo == "single":
                        p = group.spawn("faucet-single", make_faucet_cmd(db, ports[0], None, sender=True))
                        wait_health(ports[0], p)
                        intake_ports = [ports[0]]
                    else:
                        p1 = group.spawn("intake-a", make_faucet_cmd(db, ports[0], None, sender=False))
                        wait_health(ports[0], p1)  # first process applies migrations before peers start
                        p2 = group.spawn("intake-b", make_faucet_cmd(db, ports[1], None, sender=False))
                        p3 = group.spawn("sender", make_faucet_cmd(db, ports[2], None, sender=True))
                        for port, proc in zip(ports[1:], (p2, p3)):
                            wait_health(port, proc)
                        intake_ports = [ports[0], ports[1]]

                    dedup = dedup_probe(intake_ports[0], f"{topo}-{conc}")
                    t0 = time.time()
                    burst = burst_claims(intake_ports, conc, f"{topo}-{conc}")
                    b_seen, b_pending = poll_until(intake_ports[0], burst["accepted_ids"], "broadcast", timeout=15.0)
                    c_seen, c_pending = poll_until(intake_ports[0], burst["accepted_ids"], "confirmed", timeout=20.0)
                    time.sleep(0.3)
                    inv = db_invariants(db)
                    logs = group.stop()

                confirmed_ids = [cid for cid in burst["accepted_ids"] if cid in c_seen]
                e2e_ms = [(c_seen[cid] - t0) * 1000.0 for cid in confirmed_ids]
                broadcast_lags = [(b_seen[cid] - t0) * 1000.0 for cid in confirmed_ids if cid in b_seen]
                send_rate = round(len(confirmed_ids) / max(0.001, (max(c_seen.values()) - t0)), 2) if confirmed_ids else 0
                ro_conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
                mock_ops = [
                    (i["tx_hash"], i["output_index"])
                    for (raw,) in ro_conn.execute("SELECT tx_hex FROM batches")
                    for i in json.loads(raw)["inputs"]
                ]
                ro_conn.close()
                cross_batch_disjoint = len(mock_ops) == len(set(mock_ops))
                if not cross_batch_disjoint or inv["duplicate_request_ids"] or inv["shared_outpoints"]:
                    raise RuntimeError(f"invariant violation in {topo}: disjoint={cross_batch_disjoint} inv={inv}")
                results.append({
                    "topology": topo,
                    "engine": "local-mock",
                    "concurrency": conc,
                    "http": {k: v for k, v in burst.items() if k != "accepted_ids"},
                    "accepted_claims": len(burst["accepted_ids"]),
                    "pending_after_timeout": len(c_pending),
                    "observed_broadcast_lag_from_burst_start_ms": summarize_ms(broadcast_lags),
                    "observed_e2e_confirm_from_burst_start_ms": summarize_ms(e2e_ms),
                    "timing_note": "client-observed from before burst start; 50ms poll interval + Python thread scheduling adds up to ~±100ms quantization",
                    "confirmed_claims_per_s": send_rate,
                    "batch_recipient_counts": [b["recipients"] for b in inv["batches"]],
                    "invariants": {k: inv[k] for k in ("duplicate_request_ids", "shared_outpoints", "orphan_members", "claims_by_status")},
                    "dedup_probe": dedup,
                    "process_errors": logs,
                })
            finally:
                shutil.rmtree(work, ignore_errors=True)
    return results


def seed_cwbtc_fixture(db_path, count):
    """Seed cWBTC backlog directly in the isolated DB with distinct TEST-NET
    source IPs (fixture only: bypasses the 60s per-IP / 10-min per-address
    intake cooldown so sender-side cWBTC batching can be measured in seconds).
    """
    conn = sqlite3.connect(db_path)
    now = int(time.time()) - 120
    for i in range(count):
        args = bytes([0x40 + (i % 200)]) + b"\x00" * 19
        conn.execute(
            "INSERT INTO claims (asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, "
            "amount_base, source_ip, status, created_at) VALUES ('cwbtc', ?, ?, ?, 1, ?, 10000000000, ?, 'queued', ?)",
            (f"stub-cw-{i}", RECIPIENT_ADDR, RECIPIENT_CODE_HASH, args, f"192.0.2.{i + 1}", now),
        )
    conn.commit()
    conn.close()


def scenario_stub_engine(topologies):
    results = []
    for topo in topologies:
        work = tempfile.mkdtemp(prefix=f"faucet-bench-stub-{topo}-")
        try:
            stub_port = free_port()
            ports = [free_port() for _ in range(3)]
            secrets = os.path.join(work, "secrets")
            gen_keys(secrets)
            db = os.path.join(work, "stub.db")
            with ProcessGroup(work) as group:
                stub = group.spawn("pudge_stub", [
                    STUB_BIN, "--addr", f"127.0.0.1:{stub_port}",
                    "--ckb-cells", "40", "--ckb-capacity-ckb", "500000",
                    "--cwbtc-token-cells", "40", "--cwbtc-token-amount-base", "1000000000000",
                    "--cwbtc-token-capacity-ckb", "200",
                    "--cwbtc-plain-cells", "20", "--cwbtc-plain-capacity-ckb", "50000",
                    "--no-auto-confirm",
                ])
                wait_stub(stub_port, stub)

                if topo == "single":
                    p = group.spawn("faucet-single", make_faucet_cmd(db, ports[0], secrets, stub_port, sender=True))
                    wait_health(ports[0], p)
                    intake_ports = [ports[0]]
                elif topo == "dual-intake":
                    p1 = group.spawn("intake-a", make_faucet_cmd(db, ports[0], secrets, stub_port, sender=False))
                    wait_health(ports[0], p1)
                    p2 = group.spawn("intake-b", make_faucet_cmd(db, ports[1], secrets, stub_port, sender=False))
                    p3 = group.spawn("sender", make_faucet_cmd(db, ports[2], secrets, stub_port, sender=True))
                    for port, proc in zip(ports[1:], (p2, p3)):
                        wait_health(port, proc)
                    intake_ports = [ports[0], ports[1]]
                elif topo == "dual-sender":
                    p1 = group.spawn("sender-a", make_faucet_cmd(db, ports[0], secrets, stub_port, sender=True))
                    wait_health(ports[0], p1)
                    p2 = group.spawn("sender-b", make_faucet_cmd(db, ports[1], secrets, stub_port, sender=True))
                    wait_health(ports[1], p2)
                    intake_ports = [ports[0], ports[1]]

                # 1 real HTTP cWBTC claim + 1 immediate retry to prove the 60s IP cooldown holds on real HTTP.
                cw_http = http_req("POST", intake_ports[0], "/api/claims", {
                    "asset": "cwbtc", "address": RECIPIENT_ADDR, "amount": 100, "request_id": f"{topo}-cw-http",
                })
                cw_cooldown = http_req("POST", intake_ports[-1], "/api/claims", {
                    "asset": "cwbtc", "address": RECIPIENT_ADDR, "amount": 100, "request_id": f"{topo}-cw-http-2",
                })
                seed_cwbtc_fixture(db, 24)  # + 1 HTTP = 25 cWBTC -> 2 batches at max_recipients=20

                t0 = time.time()
                burst = burst_claims(intake_ports, 60, f"{topo}-ckb")  # 60 = max CKB 10k claims per IP
                submit_wall_s = time.time() - t0
                all_ids = burst["accepted_ids"] + ([cw_http[1]["id"]] if cw_http[0] == 200 else [])
                b_seen, b_pending = poll_until(intake_ports[0], all_ids, "broadcast", timeout=30.0)
                _, stats_pre_confirm, _ = http_req("GET", stub_port, "/__stats")
                # Controlled confirmation window: hold mempool pending for 2s, then confirm.
                time.sleep(2.0)
                http_req("POST", stub_port, "/__control", {"auto_confirm": True})
                c_seen, c_pending = poll_until(intake_ports[0], all_ids, "confirmed", timeout=20.0)
                _, stats_final, _ = http_req("GET", stub_port, "/__stats")
                inv = db_invariants(db)
                logs = group.stop()

            unique_hashes = {t["tx_hash"] for t in stats_final["transactions"]}
            tx_by_hash = {}
            for t in stats_final["transactions"]:
                tx_by_hash.setdefault(t["tx_hash"], t)
            # Non-vacuous cross-batch double-spend check on the stub node: the
            # stub tracks spent outpoints in a HashSet, so if two batches had
            # ever spent the same outpoint, sum(inputs) > spent_outpoints.
            sum_batch_inputs = sum(t["inputs"] for t in tx_by_hash.values())
            cross_batch_disjoint = sum_batch_inputs == stats_final["spent_outpoints"]
            if not cross_batch_disjoint or inv["duplicate_request_ids"] or inv["shared_outpoints"]:
                raise RuntimeError(f"stub invariant violation in {topo}: disjoint={cross_batch_disjoint} inv={inv}")
            conservation_ok = all(
                0 < t["fee_shannons"] <= 1_000_000
                and (t["kind"] != "cwbtc" or t["input_token_base"] == t["output_token_base"])
                for t in tx_by_hash.values()
            )
            confirm_lags = [(c_seen[cid] - b_seen[cid]) * 1000.0 for cid in all_ids if cid in c_seen and cid in b_seen]
            e2e_lags = [(c_seen[cid] - t0) * 1000.0 for cid in all_ids if cid in c_seen]
            results.append({
                "topology": topo,
                "engine": "real-pudge-engine-on-loopback-stub",
                "ckb_concurrency": 60,
                "ckb_submit_wall_s": round(submit_wall_s, 4),
                "ckb_http_counts": burst["counts"],
                "ckb_submit_latency_ms": burst["submit_latency_ms"],
                "cwbtc_http_accepted": cw_http[0],
                "cwbtc_immediate_retry_status": cw_cooldown[0],
                "total_accepted_claims": len(all_ids),
                "pending_after_timeout": len(c_pending),
                "batch_recipient_counts": [b["recipients"] for b in inv["batches"]],
                "time_to_all_broadcast_s": round(max(b_seen.values()) - t0, 4) if len(b_seen) == len(all_ids) else None,
                "broadcast_to_confirm_ms": summarize_ms(confirm_lags),
                "enqueue_to_confirm_ms": summarize_ms(e2e_lags),
                "stub_send_calls": stats_final["send_calls"],
                "db_batch_count": len(inv["batches"]),
                "duplicate_send_calls_same_hash": stats_final["send_calls"] - len(unique_hashes),
                "cross_batch_inputs_disjoint_stub": cross_batch_disjoint,
                "stub_rpc_calls_pre_confirm": stats_pre_confirm["rpc_calls"],
                "stub_rpc_calls_final": stats_final["rpc_calls"],
                "fee_and_token_conservation_ok": conservation_ok,
                "invariants": {k: inv[k] for k in ("duplicate_request_ids", "shared_outpoints", "orphan_members", "claims_by_status")},
                "process_errors": logs,
            })
        finally:
            shutil.rmtree(work, ignore_errors=True)
    return results


def scenario_cold_start_race(trials=5):
    """Probe simultaneous cold-start of two processes on an EMPTY SQLite DB."""
    outcomes = []
    for i in range(trials):
        work = tempfile.mkdtemp(prefix="faucet-bench-coldstart-")
        try:
            db = os.path.join(work, "cold.db")
            ports = [free_port(), free_port()]
            with ProcessGroup(work) as group:
                p1 = group.spawn("cold-a", make_faucet_cmd(db, ports[0], None, sender=False))
                p2 = group.spawn("cold-b", make_faucet_cmd(db, ports[1], None, sender=False))
                time.sleep(1.5)
                logs = group.stop()
                outcomes.append({
                    "trial": i + 1,
                    "exit_codes": [p1.returncode, p2.returncode],
                    "logs": logs,
                })
        finally:
            shutil.rmtree(work, ignore_errors=True)
    return outcomes


def scenario_dual_sender_contention(claim_count=200, poll_ms=10):
    """Tight-poll (10ms) dual-sender stress on loopback stub only: measures
    reconcile/build races, duplicate same-hash broadcasts and SQLITE_BUSY.
    Claims are seeded directly with distinct TEST-NET IPs to isolate the
    sender/recovery path from the 60-claim/IP HTTP quota.
    """
    work = tempfile.mkdtemp(prefix="faucet-bench-contention-")
    try:
        stub_port = free_port()
        ports = [free_port(), free_port()]
        secrets = os.path.join(work, "secrets")
        gen_keys(secrets)
        db = os.path.join(work, "contention.db")
        with ProcessGroup(work) as group:
            stub = group.spawn("pudge_stub", [
                STUB_BIN, "--addr", f"127.0.0.1:{stub_port}",
                "--ckb-cells", "25", "--ckb-capacity-ckb", "1000000",
                "--cwbtc-token-cells", "1", "--cwbtc-plain-cells", "1",
                "--no-auto-confirm",
            ])
            wait_stub(stub_port, stub)
            p1 = group.spawn("sender-a", make_faucet_cmd(db, ports[0], secrets, stub_port, sender=True, max_recipients=10, poll_ms=poll_ms))
            wait_health(ports[0], p1)
            p2 = group.spawn("sender-b", make_faucet_cmd(db, ports[1], secrets, stub_port, sender=True, max_recipients=10, poll_ms=poll_ms))
            wait_health(ports[1], p2)
            # Seed 200 CKB 10k claims (2,000,000 CKB total; 8 cells x 1,000,000 = 8M capacity).
            conn = sqlite3.connect(db)
            now = int(time.time()) - 120
            for i in range(claim_count):
                args = i.to_bytes(4, "big") + b"\x00" * 16
                conn.execute(
                    "INSERT INTO claims (asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, "
                    "amount_base, source_ip, status, created_at) VALUES ('ckb', ?, ?, ?, 1, ?, 10000, ?, 'queued', ?)",
                    (f"stress-{i}", ckb_short_address(args), RECIPIENT_CODE_HASH, args, f"198.51.100.{i % 250 + 1}", now),
                )
            conn.commit()
            conn.close()
            t0 = time.time()
            bc_deadline = time.time() + 30
            while time.time() < bc_deadline:
                c = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
                n_broadcast = c.execute("SELECT COUNT(*) FROM batches WHERE status IN ('broadcast','confirmed')").fetchone()[0]
                c.close()
                if n_broadcast >= 20:
                    break
                time.sleep(0.05)
            broadcast_elapsed_s = time.time() - t0
            _, stats_bc, _ = http_req("GET", stub_port, "/__stats")
            http_req("POST", stub_port, "/__control", {"auto_confirm": True})
            cf_deadline = time.time() + 20
            while time.time() < cf_deadline:
                c = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
                n_conf = c.execute("SELECT COUNT(*) FROM claims WHERE status = 'confirmed'").fetchone()[0]
                c.close()
                if n_conf == claim_count:
                    break
                time.sleep(0.1)
            _, stats_final, _ = http_req("GET", stub_port, "/__stats")
            inv = db_invariants(db)
            logs = group.stop()
        hashes = [t["tx_hash"] for t in stats_final["transactions"]]
        sum_batch_inputs = sum(t["inputs"] for t in stats_final["transactions"])
        if not (sum_batch_inputs == stats_final["spent_outpoints"]) or inv["duplicate_request_ids"]:
            raise RuntimeError(f"contention invariant violation: sum_inputs={sum_batch_inputs} spent={stats_final['spent_outpoints']}")
        return {
            "topology": "dual-sender-contention",
            "poll_ms": poll_ms,
            "max_recipients": 10,
            "seeded_claims": claim_count,
            "db_batch_count": len(inv["batches"]),
            "stub_send_calls": stats_final["send_calls"],
            "duplicate_send_calls_same_hash": stats_final["send_calls"] - len(set(hashes)),
            "cross_batch_inputs_disjoint_stub": sum_batch_inputs == stats_final["spent_outpoints"],
            "broadcast_wall_s": round(broadcast_elapsed_s, 4),
            "stub_rpc_calls_at_broadcast": stats_bc["rpc_calls"],
            "stub_rpc_calls_final": stats_final["rpc_calls"],
            "invariants": {k: inv[k] for k in ("duplicate_request_ids", "shared_outpoints", "orphan_members", "claims_by_status")},
            "process_errors": logs,
        }
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", required=True, help="redacted JSON evidence output path")
    parser.add_argument("--concurrencies", default="25,100,200")
    args = parser.parse_args()
    for binary in (FAUCET_BIN, STUB_BIN):
        if not os.path.exists(binary):
            raise SystemExit(f"missing binary {binary}; run cargo build --release first")

    concurrencies = [int(x) for x in args.concurrencies.split(",")]
    report = {
        "task": "task_a45e186580",
        "generated_at_utc": datetime.now(timezone.utc).isoformat(),
        "scope": "loopback 127.0.0.1 only; isolated temp SQLite DBs; synthetic 0600 keys; no real chain/wallet/network-drive",
        "host": {
            "os": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
            "logical_cpus": os.cpu_count(),
        },
        "faucet_config": {
            "sender_poll_ms": 100,
            "sender_max_recipients": 20,
            "mock_confirm_ms": 400,
            "sqlite": "WAL + synchronous=FULL + busy_timeout=5000ms",
            "quotas": "CKB 300k/address/month (Beijing) + 600k/IP/24h; cWBTC 10min/address + 60s/IP cooldown",
        },
        "mock_http": scenario_mock_http(concurrencies),
        "cold_start_empty_db_race": scenario_cold_start_race(),
        "stub_real_engine": scenario_stub_engine(["single", "dual-intake", "dual-sender"]),
        "dual_sender_contention": scenario_dual_sender_contention(),
    }
    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    with open(args.out, "w") as f:
        json.dump(report, f, indent=2)
        f.write("\n")
    print(f"Evidence written to {args.out}")
    for row in report["mock_http"]:
        print(f"[mock/{row['topology']}] conc={row['concurrency']} counts={row['http']['counts']} "
              f"submit_p95={row['http']['submit_latency_ms'].get('p95')}ms "
              f"e2e_p95={row['observed_e2e_confirm_from_burst_start_ms'].get('p95')}ms")
    for row in report["stub_real_engine"]:
        print(f"[stub/{row['topology']}] claims={row['total_accepted_claims']} "
              f"broadcast_s={row['time_to_all_broadcast_s']} dup_sends={row['duplicate_send_calls_same_hash']} "
              f"invariants={row['invariants']}")
    print(f"[stub/dual-sender-contention] batches={report['dual_sender_contention']['db_batch_count']} "
          f"sends={report['dual_sender_contention']['stub_send_calls']} "
          f"dup_sends={report['dual_sender_contention']['duplicate_send_calls_same_hash']} "
          f"busy={sum(v['sqlite_busy'] for v in report['dual_sender_contention']['process_errors'].values())}")


if __name__ == "__main__":
    main()
