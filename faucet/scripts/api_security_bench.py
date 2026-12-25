#!/usr/bin/env python3
# Offline loopback-only API concurrency & abuse probe for ckb-testnet-faucet.
# Talks ONLY to 127.0.0.1 on an ephemeral port using a local-mock release build.
import http.client
import json
import os
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time

CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"


def bech32_polymod(values):
    gen = [0x3B6A57B2, 0x26508E6D, 0x1EA119FA, 0x3D4233DD, 0x2A1462B3]
    chk = 1
    for v in values:
        b = chk >> 25
        chk = ((chk & 0x1FFFFFF) << 5) ^ v
        for i in range(5):
            if (b >> i) & 1:
                chk ^= gen[i]
    return chk


def convertbits(data, frombits, tobits, pad=True):
    acc = 0
    bits = 0
    ret = []
    maxv = (1 << tobits) - 1
    for value in data:
        acc = (acc << frombits) | value
        bits += frombits
        while bits >= tobits:
            bits -= tobits
            ret.append((acc >> bits) & maxv)
    if pad and bits:
        ret.append((acc << (tobits - bits)) & maxv)
    return ret


def short_addr(args20):
    assert len(args20) == 20
    hrp = "ckt"
    payload = bytes([0x01, 0x00]) + args20
    data = convertbits(payload, 8, 5, True)
    values = [ord(c) >> 5 for c in hrp] + [0] + [ord(c) & 31 for c in hrp] + data + [0] * 6
    mod = bech32_polymod(values) ^ 1
    checksum = [(mod >> (5 * (5 - i))) & 31 for i in range(6)]
    return hrp + "1" + "".join(CHARSET[d] for d in data + checksum)


assert short_addr(bytes([0x42] * 20)) == "ckt1qyqyysjzgfpyysjzgfpyysjzgfpyysjzgfpq29p0jm"


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def ip_str(n):
    # 10.0.0.0/8 synthetic fanout space
    return "10.%d.%d.%d" % ((n >> 16) & 255, (n >> 8) & 255, (n & 255) or 1)


def pct(sorted_vals, q):
    if not sorted_vals:
        return 0.0
    idx = min(len(sorted_vals) - 1, int(len(sorted_vals) * q))
    return round(sorted_vals[idx], 3)


def summarize(lat_ms, statuses, elapsed_s):
    lat = sorted(lat_ms)
    sc = {}
    for s in statuses:
        sc[str(s)] = sc.get(str(s), 0) + 1
    return {
        "requests": len(statuses),
        "elapsed_s": round(elapsed_s, 3),
        "rps": round(len(statuses) / elapsed_s, 1) if elapsed_s > 0 else 0,
        "p50_ms": pct(lat, 0.50),
        "p95_ms": pct(lat, 0.95),
        "p99_ms": pct(lat, 0.99),
        "max_ms": round(lat[-1], 2) if lat else 0,
        "status_counts": sc,
    }


def req_once(port, method, path, body=None, ip=None, content_type="application/json", timeout=30):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    headers = {}
    if body is not None:
        headers["Content-Type"] = content_type
    if ip is not None:
        headers["X-Forwarded-For"] = ip
    payload = json.dumps(body) if isinstance(body, (dict, list)) else body
    t0 = time.perf_counter()
    try:
        conn.request(method, path, body=payload, headers=headers)
        resp = conn.getresponse()
        data = resp.read()
        dt = (time.perf_counter() - t0) * 1000.0
        return resp.status, dict(resp.getheaders()), data, dt
    finally:
        conn.close()


class WorkerPool:
    """Persistent-thread keep-alive closed-loop load generator for a fixed duration."""

    def __init__(self, concurrency):
        self.concurrency = concurrency

    def run_duration(self, duration_s, fn):
        stop = threading.Event()
        results = []
        lock = threading.Lock()

        def worker(wid):
            conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=30)
            local_lat, local_st = [], []
            while not stop.is_set():
                t0 = time.perf_counter()
                try:
                    st, body_bytes = fn(conn, wid)
                    dt = (time.perf_counter() - t0) * 1000.0
                    local_lat.append(dt)
                    local_st.append(st)
                except Exception as e:
                    local_lat.append((time.perf_counter() - t0) * 1000.0)
                    local_st.append("EXC:" + type(e).__name__)
                    try:
                        conn.close()
                    except Exception:
                        pass
                    conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=30)
            conn.close()
            with lock:
                results.append((local_lat, local_st))

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(self.concurrency)]
        t_start = time.perf_counter()
        for t in threads:
            t.start()
        time.sleep(duration_s)
        stop.set()
        for t in threads:
            t.join()
        elapsed = time.perf_counter() - t_start
        all_lat = [x for l, _ in results for x in l]
        all_st = [x for _, s in results for x in s]
        return summarize(all_lat, all_st, elapsed), all_st


def run_burst(concurrency, total, fn, keepalive=True):
    """Closed-loop burst using exactly `concurrency` worker threads.
    With keepalive=True each thread reuses one HTTPConnection (avoids macOS ephemeral port exhaustion)."""
    gate = threading.Event()
    next_idx = [0]
    lock = threading.Lock()
    lat = [0.0] * total
    st = [0] * total

    def worker():
        gate.wait()
        conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=30)
        while True:
            with lock:
                i = next_idx[0]
                if i >= total:
                    conn.close()
                    return
                next_idx[0] += 1
            t0 = time.perf_counter()
            try:
                if keepalive:
                    code, body = fn(i, conn)
                else:
                    code, body = fn(i)
                dt = (time.perf_counter() - t0) * 1000.0
                lat[i] = dt
                st[i] = code
            except Exception as e:
                lat[i] = (time.perf_counter() - t0) * 1000.0
                st[i] = "EXC:" + type(e).__name__
                try:
                    conn.close()
                except Exception:
                    pass
                conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=30)

    t0 = time.perf_counter()
    threads = [threading.Thread(target=worker) for _ in range(min(concurrency, total))]
    for t in threads:
        t.start()
    gate.set()
    for t in threads:
        t.join()
    elapsed = time.perf_counter() - t0
    return summarize(lat, st, elapsed), []


PORT = None
RUNNING = []
VERIFIED_MODES = []


def assert_local_mock_config(cfg):
    """Hard gate before ANY benchmark traffic: only a local-mock server may be used."""
    mode = cfg.get("mode") if isinstance(cfg, dict) else None
    network = cfg.get("network") if isinstance(cfg, dict) else None
    if mode != "mock" or network != "local-mock":
        raise RuntimeError(
            "REFUSING benchmark traffic: expected local mock mode/network "
            "('mock'/'local-mock'), got mode=%r network=%r" % (mode, network)
        )


def build_isolated_server_env(db, port, rust_log, sender, stats):
    """Strip ALL inherited FAUCET_* variables and pin deterministic local-mock config."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("FAUCET_")}
    env.update({
        "FAUCET_DB": db,
        "FAUCET_ADDR": "127.0.0.1:%d" % port,
        "FAUCET_REAL_CKB": "false",
        "FAUCET_REAL_CWBTC": "false",
        "FAUCET_NO_SENDER": "false" if sender else "true",
        "FAUCET_TRUSTED_PROXY_HOPS": "1",
        "FAUCET_STATS_ENABLED": "true" if stats else "false",
        "RUST_LOG": rust_log,
        "FAUCET_SENDER_POLL_MS": "200",
    })
    return env


def start_server(db, log_path, rust_log="faucet=info", sender=False, stats=True):
    port = free_port()
    env = build_isolated_server_env(db, port, rust_log, sender, stats)
    logf = open(log_path, "ab")
    args = [BIN, "--db", db, "--addr", "127.0.0.1:%d" % port]
    if not sender:
        args.append("--no-sender")
    proc = subprocess.Popen(args, env=env, stdout=logf, stderr=subprocess.STDOUT)
    RUNNING.append((proc, logf))
    deadline = time.time() + 30
    try:
        while time.time() < deadline:
            if proc.poll() is not None:
                raise RuntimeError("faucet exited early (must be a --features local-mock binary); see " + log_path)
            try:
                st, _, _, _ = req_once(port, "GET", "/healthz")
                if st == 200:
                    # Hard mode gate BEFORE any claim/load traffic.
                    st_cfg, _, body_cfg, _ = req_once(port, "GET", "/api/config")
                    cfg = json.loads(body_cfg) if st_cfg == 200 else {}
                    assert_local_mock_config(cfg)
                    VERIFIED_MODES.append({
                        "mode": cfg.get("mode"),
                        "network": cfg.get("network"),
                        "sender_expected": bool(sender),
                    })
                    global PORT
                    PORT = port
                    return proc, logf, port
            except RuntimeError:
                raise
            except Exception:
                pass
            time.sleep(0.1)
        raise RuntimeError("faucet did not become healthy")
    except Exception:
        stop_server(proc, logf)
        raise


def stop_server(proc, logf):
    proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)
    logf.close()
    if (proc, logf) in RUNNING:
        RUNNING.remove((proc, logf))


def http_fn(method, path, ip_mode=None):
    def fn(conn, wid):
        headers = {}
        if ip_mode is not None:
            headers["X-Forwarded-For"] = ip_str(1_000_000 + wid * 100000)
        conn.request(method, path, headers=headers)
        r = conn.getresponse()
        b = r.read()
        return r.status, b
    return fn


def main():
    global PORT, BIN
    import argparse
    import platform
    script_dir = os.path.dirname(os.path.abspath(__file__))
    repo = os.path.abspath(os.path.join(script_dir, "..", ".."))
    default_bin = os.path.join(repo, "faucet", "target", "release", "faucet")
    ap = argparse.ArgumentParser(description="Offline loopback-only API concurrency & abuse probe (local-mock build).")
    ap.add_argument("--bin", default=default_bin, help="Path to faucet binary built with --features local-mock (release recommended)")
    ap.add_argument("--out", default=os.path.join(tempfile.gettempdir(), "faucet-api-bench-latest.json"), help="Output JSON path (defaults to temp file so committed evidence is never overwritten accidentally)")
    ap.add_argument("--self-test-env", action="store_true", help="Run only the environment-pollution isolation self-test and exit")
    args = ap.parse_args()
    BIN = os.path.abspath(args.bin)
    if not os.path.isfile(BIN) or not os.access(BIN, os.X_OK):
        raise SystemExit("faucet binary not found/executable: %s\nBuild with: cargo build --release --locked --features local-mock --manifest-path faucet/Cargo.toml --bin faucet" % BIN)
    if args.self_test_env:
        run_env_self_test()
        return
    tmp = tempfile.mkdtemp(prefix="faucet-api-audit-")
    out = {"meta": {
        "date_unix": int(time.time()),
        "scope": "loopback 127.0.0.1 only, local-mock release binary, isolated temp SQLite, zero external RPC",
        "python": "stdlib http.client keep-alive workers",
        "platform": platform.platform(),
        "machine": platform.machine(),
        "cpu_count": os.cpu_count(),
        "client_ip_simulation": "FAUCET_TRUSTED_PROXY_HOPS=1 with synthetic X-Forwarded-For on loopback",
    }}
    try:
        db = os.path.join(tmp, "bench.db")
        log1 = os.path.join(tmp, "server1.log")
        proc, logf, port = start_server(db, log1, rust_log="faucet=info", sender=False)

        # Seed 10,000 historical rows directly via sqlite3 (single short txn).
        sdb = sqlite3.connect(db, timeout=10)
        sdb.execute("PRAGMA busy_timeout=10000")
        base_now = int(time.time()) - 7200
        rows = []
        for i in range(10000):
            addr = short_addr(i.to_bytes(20, "big"))
            st = "confirmed" if i % 10 < 7 else ("queued" if i % 10 < 9 else "broadcast")
            rows.append(("ckb" if i % 3 else "cwbtc", "seed-%d" % i, addr, i.to_bytes(32, "big"), 1, i.to_bytes(20, "big"),
                         10000 if i % 3 else 10_000_000_000, "198.51.100.%d" % (i % 250 + 1), st, base_now + i))
        sdb.executemany(
            "INSERT INTO claims (asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, amount_base, source_ip, status, created_at) VALUES (?,?,?,?,?,?,?,?,?,?)",
            rows,
        )
        sdb.commit()
        sdb.close()

        reads = {}
        for conc in (20, 100):
            reads["healthz_c%d" % conc] = WorkerPool(conc).run_duration(3, http_fn("GET", "/healthz"))[0]
            reads["config_c%d" % conc] = WorkerPool(conc).run_duration(3, http_fn("GET", "/api/config"))[0]
            reads["history_default_c%d" % conc] = WorkerPool(conc).run_duration(3, http_fn("GET", "/api/claims/history"))[0]
            reads["history_limit50_ckb_c%d" % conc] = WorkerPool(conc).run_duration(3, http_fn("GET", "/api/claims/history?limit=50&asset=ckb"))[0]

            def get_by_id(conn, wid, ctr=[0]):
                ctr[0] += 1
                cid = (ctr[0] % 10000) + 1
                conn.request("GET", "/api/claims/%d" % cid)
                r = conn.getresponse()
                return r.status, r.read()
            reads["claim_by_id_c%d" % conc] = WorkerPool(conc).run_duration(3, get_by_id)[0]

        out["reads_info_logging"] = reads

        # /api/stats response check & access-log bypass check
        before_size = os.path.getsize(log1)
        st, hdrs, body_b, _ = req_once(port, "GET", "/api/stats")
        time.sleep(0.3)
        with open(log1, "rb") as f:
            f.seek(before_size)
            new_log = f.read().decode("utf-8", "replace")
        out["stats_endpoint"] = {
            "enabled_status": st,
            "cache_control": hdrs.get("cache-control"),
            "logged_in_info_log": "/api/stats" in new_log,
            "x_content_type_options": hdrs.get("x-content-type-options"),
            "sample_keys": list(json.loads(body_b).keys()),
        }
        # Confirm /api/stats 404 when disabled is covered by Rust tests; test CORS & body limits here:
        st_txt, hdrs_txt, _, _ = req_once(port, "POST", "/api/claims", '{"asset":"ckb"}', ip="203.0.113.1", content_type="text/plain")
        big_body = json.dumps({"asset": "ckb", "address": "x", "amount": 10000, "request_id": "z" * 20_000})
        try:
            st_big, _, _, _ = req_once(port, "POST", "/api/claims", big_body, ip="203.0.113.2")
        except Exception as e:
            st_big = "early_close:" + type(e).__name__
        st_opt, hdrs_opt, _, _ = req_once(port, "OPTIONS", "/api/claims", None, ip="203.0.113.3")
        st_orig, hdrs_orig, _, _ = req_once(port, "GET", "/api/claims/history", None, ip="203.0.113.4")
        acao = [k for k in hdrs_orig if k.lower() == "access-control-allow-origin"]
        out["edge_cases"] = {
            "text_plain_post_status": st_txt,
            "oversized_20kib_body_status": st_big,
            "options_status": st_opt,
            "cors_allow_origin_header_present": bool(acao),
            "cache_control_on_gets": {
                p: req_once(port, "GET", p)[1].get("cache-control") for p in ["/api/config", "/api/claims/history", "/api/claims/1", "/healthz"]
            },
            "security_headers_on_html": {k: v for k, v in req_once(port, "GET", "/")[1].items() if k.lower() in ("x-frame-options", "content-security-policy", "x-content-type-options", "strict-transport-security")},
        }

        # Write burst: distinct IP + distinct address per request (all within quotas)
        writes = {}
        ip_base = [10_000_000]
        addr_ctr = [20_000_000]

        def make_claim(i):
            ip_n = ip_base[0]
            ip_base[0] += 1
            ac_n = addr_ctr[0]
            addr_ctr[0] += 1
            return ip_str(ip_n), {
                "asset": "ckb",
                "address": short_addr(ac_n.to_bytes(20, "big")),
                "amount": 10000,
                "request_id": "wr-%d-%d" % (ip_n, ac_n),
            }

        def write_burst(conc, total):
            payloads = []
            for _ in range(total):
                ip, body = make_claim(0)
                payloads.append((ip, json.dumps(body)))
            def fn(i, conn):
                ip, payload = payloads[i]
                conn.request("POST", "/api/claims", body=payload, headers={"Content-Type": "application/json", "X-Forwarded-For": ip})
                r = conn.getresponse()
                return r.status, r.read()
            return run_burst(conc, total, fn, keepalive=True)

        for conc, total in [(25, 500), (100, 2000), (200, 4000), (500, 10000)]:
            res, _ = write_burst(conc, total)
            res["concurrency"] = conc
            res["target_requests"] = total
            writes["c%d" % conc] = res
        out["writes_distinct_ip_and_address_no_sender"] = writes

        # 429 flood from ONE over-quota IP, while legitimate distinct-IP POSTs run concurrently
        atk_ip = "203.0.113.250"
        # Exhaust attacker IP CKB quota (600,000 = 60 x 10,000 from distinct addresses)
        atk_payloads = []
        for k in range(60):
            ac_n = addr_ctr[0]
            addr_ctr[0] += 1
            atk_payloads.append(json.dumps({
                "asset": "ckb",
                "address": short_addr(ac_n.to_bytes(20, "big")),
                "amount": 10000,
                "request_id": "atk-init-%d" % k,
            }))
        for p in atk_payloads:
            req_once(port, "POST", "/api/claims", p, ip=atk_ip)

        # Background 429 flood: 40 threads hammering with fresh valid addresses + fresh request_ids from atk_ip
        stop_flood = threading.Event()
        flood_stats = []
        flood_lock = threading.Lock()

        def flood_worker(wid):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
            ctr = 0
            l_st = []
            while not stop_flood.is_set():
                ctr += 1
                body = json.dumps({
                    "asset": "ckb",
                    "address": short_addr((addr_ctr[0] + wid * 10_000_000 + ctr).to_bytes(20, "big")),
                    "amount": 10000,
                    "request_id": "flood-%d-%d-%d" % (wid, int(time.time()), ctr),
                })
                t0 = time.perf_counter()
                try:
                    conn.request("POST", "/api/claims", body=body, headers={"Content-Type": "application/json", "X-Forwarded-For": atk_ip})
                    r = conn.getresponse()
                    r.read()
                    l_st.append((r.status, (time.perf_counter() - t0) * 1000.0))
                except Exception as e:
                    l_st.append(("EXC", (time.perf_counter() - t0) * 1000.0))
                    conn.close()
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
            conn.close()
            with flood_lock:
                flood_stats.extend(l_st)

        fl_threads = [threading.Thread(target=flood_worker, args=(i,)) for i in range(40)]
        t_flood0 = time.perf_counter()
        for t in fl_threads:
            t.start()
        time.sleep(0.5)  # let flood reach steady state

        # Legitimate POSTs from fresh IPs/addresses during the 429 flood
        leg_res, _ = write_burst(20, 300)
        time.sleep(0.5)
        stop_flood.set()
        for t in fl_threads:
            t.join()
        flood_elapsed = time.perf_counter() - t_flood0

        f_codes = {}
        f_lat = []
        for s, l in flood_stats:
            f_codes[str(s)] = f_codes.get(str(s), 0) + 1
            f_lat.append(l)
        f_lat.sort()
        out["abuse_429_flood"] = {
            "flood_from_single_ip_40_threads": {
                "status_counts": f_codes,
                "measured_wall_s": round(flood_elapsed, 3),
                "rps": round(len(flood_stats) / flood_elapsed, 1),
                "p50_ms": pct(f_lat, 0.5),
                "p95_ms": pct(f_lat, 0.95),
            },
            "legitimate_distinct_ip_posts_during_flood_c20": leg_res,
        }

        # Measure 429 log volume directly (fresh server log offset)
        lp_off = os.path.getsize(log1)
        stop_flood.clear()
        flood_stats.clear()
        fl_threads = [threading.Thread(target=flood_worker, args=(i,)) for i in range(40)]
        for t in fl_threads:
            t.start()
        time.sleep(5.0)
        stop_flood.set()
        for t in fl_threads:
            t.join()
        time.sleep(0.3)
        with open(log1, "rb") as lf:
            lf.seek(lp_off)
            chunk = lf.read()
        line_count = chunk.count(b"\n")
        out["abuse_429_log_volume_5s"] = {
            "requests": len(flood_stats),
            "status_counts": {str(s): sum(1 for x, _ in flood_stats if x == s) for s in set(x for x, _ in flood_stats)},
            "log_bytes_written": len(chunk),
            "log_lines_written": line_count,
            "log_lines_per_request": round(line_count / max(1, len(flood_stats)), 3),
            "approx_log_mb_per_day_at_sustained_rate": round((len(chunk) / 5.0) * 86400 / 1e6, 1),
        }

        stop_server(proc, logf)

        # 400 invalid-request flood: default info logging vs RUST_LOG=error (suppressing warn logs)
        out["invalid_400_flood_logging_impact"] = {}
        for label, rlog in [("faucet_info_default", "faucet=info"), ("faucet_warn_no_info", "faucet=warn")]:
            db2 = os.path.join(tmp, "bench400_%s.db" % label)
            lp = os.path.join(tmp, "log400_%s.log" % label)
            p2, lf2, port2 = start_server(db2, lp, rust_log=rlog, sender=False)
            sz0 = os.path.getsize(lp)
            def bad_fn(conn, wid):
                body = '{"asset":"ckb","address":"ckt1bad","amount":10000,"request_id":"bad-%d"}' % int(time.time() * 1000000 % 100000000)
                conn.request("POST", "/api/claims", body=body, headers={"Content-Type": "application/json", "X-Forwarded-For": "198.51.100.77"})
                r = conn.getresponse()
                return r.status, r.read()
            res, _ = WorkerPool(50).run_duration(5, bad_fn)
            time.sleep(0.3)
            sz1 = os.path.getsize(lp)
            with open(lp, "rb") as f:
                f.seek(sz0)
                raw = f.read()
            lines = raw.count(b"\n")
            out["invalid_400_flood_logging_impact"][label] = {
                "rust_log": rlog,
                "result": res,
                "log_bytes_written": sz1 - sz0,
                "log_lines_written": lines,
                "log_lines_per_request": round(lines / max(1, res["requests"]), 3),
                "approx_log_mb_per_day_at_sustained_rate": round(((sz1 - sz0) / 5.0) * 86400 / 1e6, 1),
            }
            stop_server(p2, lf2)

        # Write with sender enabled (mock sender active, writing batches/status updates to same SQLite)
        db3 = os.path.join(tmp, "bench_sender.db")
        lp3 = os.path.join(tmp, "log_sender.log")
        p3, lf3, port3 = start_server(db3, lp3, rust_log="faucet=info", sender=True)
        out["writes_with_mock_sender_running"] = write_burst(100, 2000)[0]
        # Verify the mock sender actually batched claims (guards against FAUCET_NO_SENDER pollution).
        time.sleep(0.6)
        ro = sqlite3.connect("file:%s?mode=ro" % db3, uri=True)
        batches_created = ro.execute("SELECT COUNT(*) FROM batches").fetchone()[0]
        non_queued_claims = ro.execute("SELECT COUNT(*) FROM claims WHERE status != 'queued'").fetchone()[0]
        ro.close()
        if batches_created < 1 or non_queued_claims < 1:
            raise RuntimeError("mock sender produced 0 batches; sender scenario did not run")
        out["mock_sender_verified"] = {
            "batches_created": batches_created,
            "non_queued_claims": non_queued_claims,
        }
        # Read history concurrently while sender is actively batching/broadcasting queued claims
        out["reads_during_active_mock_sender"] = WorkerPool(50).run_duration(3, http_fn("GET", "/api/claims/history"))[0]
        stop_server(p3, lf3)

        out["meta"]["verified_service_modes"] = list(VERIFIED_MODES)
        out["meta"]["verified_server_count"] = len(VERIFIED_MODES)

        out_path = os.path.abspath(args.out)
        os.makedirs(os.path.dirname(out_path), exist_ok=True)
        with open(out_path, "w") as f:
            json.dump(out, f, indent=2, ensure_ascii=False)
        print(json.dumps(out, indent=2, ensure_ascii=False))
        print("\nWROTE:", out_path)
    finally:
        for p, lf in list(RUNNING):
            try:
                stop_server(p, lf)
            except Exception:
                pass
        shutil.rmtree(tmp, ignore_errors=True)


def run_env_self_test():
    """Regression test: hostile FAUCET_* shell environment must not flip mode or disable mock sender."""
    for bad in [{"mode": "pudge-real", "network": "ckb_testnet"}, {"mode": "mock"}, {}]:
        raised = False
        try:
            assert_local_mock_config(bad)
        except RuntimeError:
            raised = True
        if not raised:
            raise SystemExit("self-test failed: gate accepted non-mock config %r" % bad)

    saved_env = dict(os.environ)
    tmp = tempfile.mkdtemp(prefix="faucet-env-selftest-")
    try:
        os.environ.update({
            "FAUCET_REAL_CKB": "true",
            "FAUCET_REAL_CWBTC": "true",
            "FAUCET_PUDGE_SECRETS": "/nonexistent/should-never-be-read.json",
            "FAUCET_PUDGE_CWBTC_SECRETS": "/nonexistent/should-never-be-read-cw.json",
            "FAUCET_PUDGE_RPC": "http://127.0.0.1:1",
            "FAUCET_PUDGE_INDEXER": "http://127.0.0.1:1",
            "FAUCET_NO_SENDER": "true",
            "FAUCET_DB": "/nonexistent/polluted.db",
            "FAUCET_ADDR": "127.0.0.1:1",
            "FAUCET_STATS_ENABLED": "not-a-bool",
        })
        p1, lf1, _ = start_server(os.path.join(tmp, "a.db"), os.path.join(tmp, "a.log"), sender=False, stats=True)
        body = json.dumps({
            "asset": "ckb",
            "address": short_addr(bytes([0x77] * 20)),
            "amount": 10000,
            "request_id": "env-selftest-a",
        })
        st, _, _, _ = req_once(PORT, "POST", "/api/claims", body, ip="203.0.113.200")
        if st != 200:
            raise SystemExit("self-test failed: intake claim returned HTTP %s under polluted env" % st)
        stop_server(p1, lf1)

        p2, lf2, _ = start_server(os.path.join(tmp, "b.db"), os.path.join(tmp, "b.log"), sender=True, stats=True)
        st, _, b2, _ = req_once(
            PORT, "POST", "/api/claims",
            json.dumps({
                "asset": "ckb",
                "address": short_addr(bytes([0x78] * 20)),
                "amount": 10000,
                "request_id": "env-selftest-b",
            }),
            ip="203.0.113.201",
        )
        if st != 200:
            raise SystemExit("self-test failed: claim for sender scenario returned HTTP %s" % st)
        claim_id = json.loads(b2)["id"]
        deadline = time.time() + 10
        batched = False
        while time.time() < deadline:
            st_g, _, bg, _ = req_once(PORT, "GET", "/api/claims/%d" % claim_id, ip="203.0.113.201")
            if st_g == 200 and json.loads(bg).get("batch_id") is not None:
                batched = True
                break
            time.sleep(0.1)
        stop_server(p2, lf2)
        if not batched:
            raise SystemExit("self-test failed: mock sender did not batch within 10s (FAUCET_NO_SENDER pollution?)")

        print(json.dumps({
            "self_test_env_isolation": "PASS",
            "verified_service_modes": list(VERIFIED_MODES),
            "mock_sender_batched_under_polluted_no_sender": batched,
        }, indent=2))
    finally:
        for p, lf in list(RUNNING):
            try:
                stop_server(p, lf)
            except Exception:
                pass
        os.environ.clear()
        os.environ.update(saved_env)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
