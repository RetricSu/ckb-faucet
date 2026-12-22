//! End-to-end test for the `faucet-ops` maintenance CLI against the loopback
//! `pudge_stub` (local-mock feature).
//!
//! Covers: cells inventory, split (dry-run + send + status), CKB sweep and
//! cWBTC sweep with token/capacity conservation asserted from the stub's own
//! bookkeeping.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

fn ops_bin() -> &'static str {
    env!("CARGO_BIN_EXE_faucet-ops")
}

/// `cargo test` builds examples into `target/<profile>/examples/`; locate the
/// stub binary relative to this test's own executable (`target/<profile>/deps/`).
fn stub_bin() -> PathBuf {
    // The test executable's own path varies (deps/ vs build/<hash>/), so
    // walk the ancestors of the current exe looking for `examples/pudge_stub`
    // under the target profile directory; build the example once (same
    // command as verify-inventory-replenishment.sh) if not found on chain.
    fn search() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let mut cur = exe.parent();
        while let Some(d) = cur {
            let cand = d.join("examples").join("pudge_stub");
            if cand.exists() {
                return Some(cand);
            }
            cur = d.parent();
        }
        None
    }
    if let Some(p) = search() {
        return p;
    }
    let status = Command::new("cargo")
        .args([
            "build", "--offline", "--locked", "--features", "local-mock",
            "--example", "pudge_stub",
        ])
        .status()
        .expect("cargo build pudge_stub");
    assert!(status.success(), "failed to build pudge_stub example");
    search().expect("pudge_stub example not found near the test executable")
}

struct ProcGuard(pub Child);

impl Drop for ProcGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn http(port: u16, method: &str, path: &str, body: Option<Value>) -> Value {
    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect stub");
    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let text = String::from_utf8_lossy(&raw);
    let (_head, body) = text.split_once("\r\n\r\n").expect("http response split");
    serde_json::from_str(body).expect("json body")
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn run_ops(args: &[&str]) -> (bool, String) {
    let out = Command::new(ops_bin())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run faucet-ops");
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

fn read_address(path: &Path) -> String {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    v["address"].as_str().unwrap().to_string()
}

#[test]
fn ops_split_and_sweep_against_stub() {
    let work = std::env::temp_dir().join(format!("faucet-ops-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).unwrap();
    let keys = work.join("keys");
    std::fs::create_dir_all(&keys).unwrap();

    // 1. Synthetic keys for wallet A (CKB) and wallet B (cWBTC).
    let gen = Command::new(stub_bin())
        .arg("--gen-synthetic-keys")
        .arg(&keys)
        .output()
        .unwrap();
    assert!(gen.status.success(), "gen-synthetic-keys failed");
    let ckb_key = keys.join("ckb-hot.json");
    let cwbtc_key = keys.join("cwbtc-hot.json");
    let addr_a = read_address(&ckb_key);
    let addr_b = read_address(&cwbtc_key);

    // 2. Start the stub: A has 2x15,000 CKB plain cells; B has
    //    2x(100 cWBTC @ 200 CKB) + 1x2,000 CKB plain.
    let port = free_port();
    let stub = ProcGuard(
        Command::new(stub_bin())
            .arg("--addr")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--ckb-address")
            .arg(&addr_a)
            .arg("--cwbtc-address")
            .arg(&addr_b)
            .arg("--ckb-cells")
            .arg("2")
            .arg("--ckb-capacity-ckb")
            .arg("15000")
            .arg("--cwbtc-token-cells")
            .arg("2")
            .arg("--cwbtc-token-amount-base")
            .arg("10000000000")
            .arg("--cwbtc-token-capacity-ckb")
            .arg("200")
            .arg("--cwbtc-plain-cells")
            .arg("1")
            .arg("--cwbtc-plain-capacity-ckb")
            .arg("2000")
            .arg("--no-auto-confirm")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    for _ in 0..100 {
        if std::panic::catch_unwind(|| {
            TcpStream::connect(("127.0.0.1", port)).is_ok()
        })
        .unwrap_or(false)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let base = format!("http://127.0.0.1:{port}");
    let evidence = work.join("evidence");
    let ev = |s: &str| evidence.join(s);
    let common: Vec<String> = vec![
        "--rpc".into(), base.clone(),
        "--indexer".into(), base.clone(),
        "--min-confirmations".into(), "4".into(),
        "--evidence-dir".into(), evidence.display().to_string(),
    ];
    let with_common = |extra: &[&str]| -> Vec<String> {
        let mut v = common.clone();
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };

    // 3. cells: A shows 2 plain cells.
    let args = with_common(&["cells", "--secrets", ckb_key.to_str().unwrap()]);
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, out) = run_ops(&argrefs);
    assert!(ok, "cells failed:\n{out}");
    assert!(out.matches("kind=plain").count() == 2, "A should have 2 plain cells:\n{out}");

    // 4. split dry-run: no evidence, no tx.
    let plain_ids: Vec<String> = out
        .lines()
        .filter(|l| l.contains("kind=plain"))
        .map(|l| l.split_whitespace().next().unwrap().to_string())
        .collect();
    let op_a = plain_ids[0].clone();
    let op_a2 = plain_ids[1].clone();
    let args = with_common(&[
        "split", "--secrets", ckb_key.to_str().unwrap(), "--tag", "s1-dry",
        "--input", op_a.as_str(), "--outputs", "5000,5000",
    ]);
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, out) = run_ops(&argrefs);
    assert!(ok, "split dry-run failed:\n{out}");
    assert!(out.contains("dry-run"), "expected dry-run marker:\n{out}");
    assert!(!ev("s1-dry.json").exists(), "dry-run must not write evidence");

    let stats = http(port, "GET", "/__stats", None);
    assert_eq!(stats["send_calls"], 0);
    assert!(stats["rpc_calls"]["estimate_cycles"].is_null());

    // 5. split --send with a pause before broadcast: while the process is
    //    still running, the evidence file must already exist and parse.
    let args = with_common(&[
        "split", "--secrets", ckb_key.to_str().unwrap(), "--tag", "s1",
        "--input", op_a.as_str(), "--outputs", "5000,5000", "--send", "--sender-paused-ack",
    ]);
    let child = Command::new(ops_bin())
        .args(&args)
        .env("FAUCET_OPS_PAUSE_BEFORE_BROADCAST_SECS", "3")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn split --send");
    std::thread::sleep(Duration::from_millis(1200));
    assert!(ev("s1.json").exists(), "evidence must be persisted BEFORE broadcast");
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string()
        + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "split --send failed:\n{text}");
    assert!(text.contains("已广播"), "expected broadcast marker:\n{text}");
    // No explicit --evidence-dir: exercise the container environment default.
    let status = |wait: &str| {
        Command::new(ops_bin())
            .env("FAUCET_OPS_EVIDENCE_DIR", &evidence)
            .args(["status", "--tag", "s1", "--wait", wait])
            .output().unwrap().status.code()
    };
    assert_eq!(status("0"), Some(3));
    assert_eq!(status("1"), Some(3));
    http(port, "POST", "/__control", Some(json!({"report_rejected": true})));
    assert_eq!(status("60"), Some(4));
    http(port, "POST", "/__control", Some(json!({"report_rejected": false})));

    // 6c. resend while the split tx is still pending: the pending occupancy
    //     binds the replay; stub accepts the same bytes and the CLI's hash
    //     comparison passes.
    let args = with_common(&["resend", "--tag", "s1", "--sender-paused-ack"]);
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, out) = run_ops(&argrefs);
    assert!(ok, "resend of pending tag failed:\n{out}");
    assert!(out.contains("重播成功"), "expected replay success:\n{out}");

    http(port, "POST", "/__control", Some(json!({"auto_confirm": true})));
    let args = with_common(&["status", "--tag", "s1", "--wait", "60"]);
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, out) = run_ops(&argrefs);
    assert!(ok && out.contains("Committed"), "split not committed:\n{out}");

    // 6. A now has 3 plain cells (5000 + 5000 + ~5000 change).
    let args = with_common(&["cells", "--secrets", ckb_key.to_str().unwrap()]);
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, out) = run_ops(&argrefs);
    assert!(ok, "cells after split failed:\n{out}");
    let distinct: std::collections::HashSet<&str> = out
        .lines()
        .filter(|l| l.contains("kind=plain"))
        .map(|l| l.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(distinct.len(), 4, "A should have 4 distinct plain cells after split:\n{out}");

    // 6b. Evidence is immutable: reusing tag `s1` is refused (use the second
    //     original cell, which is still live at this point).
    let args = with_common(&[
        "split", "--secrets", ckb_key.to_str().unwrap(), "--tag", "s1",
        "--input", op_a2.as_str(), "--outputs", "5000,5000", "--send", "--sender-paused-ack",
    ]);
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, out) = run_ops(&argrefs);
    assert!(!ok && out.contains("已存在"), "tag reuse must be refused:\n{out}");

    // 7. CKB sweep: A -> B (single output to destination).
    let args = with_common(&[
        "sweep", "--secrets", ckb_key.to_str().unwrap(), "--to", addr_b.as_str(),
        "--asset", "ckb", "--tag", "sw1", "--send", "--sender-paused-ack",
    ]);
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, out) = run_ops(&argrefs);
    assert!(ok, "sweep ckb failed:\n{out}");
    let args = with_common(&["status", "--tag", "sw1", "--wait", "60"]);
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, out) = run_ops(&argrefs);
    assert!(ok && out.contains("Committed"), "sweep ckb not committed:\n{out}");

    // 8. cWBTC sweep: B -> A (token + plain consolidated, token conserved).
    let args = with_common(&[
        "sweep", "--secrets", cwbtc_key.to_str().unwrap(), "--to", addr_a.as_str(),
        "--asset", "cwbtc", "--tag", "sw2", "--send", "--sender-paused-ack",
    ]);
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, out) = run_ops(&argrefs);
    assert!(ok, "sweep cwbtc failed:\n{out}");
    let args = with_common(&["status", "--tag", "sw2", "--wait", "60"]);
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, out) = run_ops(&argrefs);
    assert!(ok && out.contains("Committed"), "sweep cwbtc not committed:\n{out}");

    // 9. Stub-side invariants: every recorded tx pays <= 0.01 CKB and the
    //    cWBTC tx conserves its token amount.
    let stats = http(port, "GET", "/__stats", None);
    assert!(stats["rpc_calls"]["estimate_cycles"].is_null());
    let txs = stats["transactions"].as_array().expect("transactions");
    // The resend replayed the same bytes: 4 sends, and unique tx hashes are
    // still exactly the 3 constructed transactions.
    assert!(txs.len() >= 4, "expected >=4 sends (split + resend + 2 sweeps)");
    let mut unique: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut sum_inputs = 0u64;
    for t in txs {
        let fee = t["fee_shannons"].as_u64().unwrap();
        assert!(fee > 0 && fee <= 1_000_000, "fee {fee} outside (0, 0.01 CKB]");
        if unique.insert(t["tx_hash"].as_str().unwrap()) {
            sum_inputs += t["inputs"].as_u64().unwrap();
        }
        if t["kind"] == "cwbtc" {
            assert_eq!(
                t["input_token_base"].as_u64().unwrap(),
                t["output_token_base"].as_u64().unwrap(),
                "cwbtc token must be conserved"
            );
        }
    }
    assert_eq!(unique.len(), 3, "resend must not create a second distinct transaction");
    assert_eq!(
        sum_inputs, stats["spent_outpoints"].as_u64().unwrap(),
        "stub spent_outpoints must equal the sum of unique tx inputs (no double spend)"
    );

    drop(stub);
    let _ = std::fs::remove_dir_all(&work);
}
