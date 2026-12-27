//! End-to-end test for the `faucet-ops` maintenance CLI against the loopback
//! `pudge_stub` (local-mock feature).
//!
//! Covers: cells inventory, split (dry-run + send + status), CKB sweep and
//! cWBTC sweep with token/capacity conservation asserted from the stub's own
//! bookkeeping, plus external-funding `replenish` (dry-run/send, no sender ack,
//! SIGKILL interruption resume via `resend`, tag anti-overwrite, `.pending`
//! isolation, exact N target cells, conservation and `release`).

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
/// Always builds once per test process first (with an explicit `--manifest-path`
/// so cwd never matters) so a freshly modified `pudge_stub.rs` is never shadowed
/// by a stale binary from an earlier build.
fn stub_bin() -> PathBuf {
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
    static STUB: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    STUB.get_or_init(|| {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let status = Command::new("cargo")
            .arg("build")
            .args(["--offline", "--locked", "--features", "local-mock", "--manifest-path"])
            .arg(&manifest)
            .args(["--example", "pudge_stub"])
            .status()
            .expect("cargo build pudge_stub");
        assert!(status.success(), "failed to build pudge_stub example");
        search().expect("pudge_stub example not found near the test executable")
    })
    .clone()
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
    let (code, text) = run_ops_code(args);
    (code == Some(0), text)
}

fn run_ops_code(args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(ops_bin())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run faucet-ops");
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code(), text)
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

/// Sum of claimed outpoints across all `.pending/<wallet>.json` ledgers.
fn pending_entry_count(evidence_dir: &Path) -> usize {
    let pending_dir = evidence_dir.join(".pending");
    let Ok(rd) = std::fs::read_dir(&pending_dir) else { return 0 };
    let mut total = 0;
    for entry in rd {
        let p = entry.unwrap().path();
        if p.extension().and_then(|s| s.to_str()) == Some("json") {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
            total += v.as_object().expect("pending registry object").len();
        }
    }
    total
}

#[test]
fn ops_replenish_against_stub() {
    use std::os::unix::fs::PermissionsExt;

    let work = std::env::temp_dir().join(format!("faucet-ops-replenish-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).unwrap();
    let keys = work.join("keys");
    std::fs::create_dir_all(&keys).unwrap();

    // 1. Two independent synthetic keys: target hot wallet (`hot.json`) and
    //    EXTERNAL source funding wallet (`funding.json`). Both locks are
    //    tracked by the stub (hot = stub `ckb` wallet; funding = stub `cwbtc`
    //    wallet seeded with 0 token cells and plain CKB reserve cells only).
    let gen = Command::new(stub_bin())
        .arg("--gen-synthetic-keys")
        .arg(&keys)
        .output()
        .unwrap();
    assert!(gen.status.success(), "gen-synthetic-keys failed");
    let hot_key = work.join("hot.json");
    let funding_key = work.join("funding.json");
    std::fs::copy(keys.join("ckb-hot.json"), &hot_key).unwrap();
    std::fs::copy(keys.join("cwbtc-hot.json"), &funding_key).unwrap();
    std::fs::set_permissions(&hot_key, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(&funding_key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let addr_hot = read_address(&hot_key);
    let addr_src = read_address(&funding_key);
    assert_ne!(addr_hot, addr_src);

    // Hot wallet starts with 2 plain CKB cells of 100,000 CKB; source funding
    // wallet has 10 plain CKB cells of 50,000 CKB (500,000 CKB) and 0 tokens.
    let port = free_port();
    let stub = ProcGuard(
        Command::new(stub_bin())
            .arg("--addr")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--ckb-address")
            .arg(&addr_hot)
            .arg("--cwbtc-address")
            .arg(&addr_src)
            .arg("--ckb-cells")
            .arg("2")
            .arg("--ckb-capacity-ckb")
            .arg("100000")
            .arg("--cwbtc-token-cells")
            .arg("0")
            .arg("--cwbtc-plain-cells")
            .arg("10")
            .arg("--cwbtc-plain-capacity-ckb")
            .arg("50000")
            .arg("--no-auto-confirm")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    for _ in 0..100 {
        if std::panic::catch_unwind(|| TcpStream::connect(("127.0.0.1", port)).is_ok())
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
    let ops = |extra: &[&str]| -> (Option<i32>, String) {
        let mut v = common.clone();
        v.extend(extra.iter().map(|s| s.to_string()));
        let refs: Vec<&str> = v.iter().map(|s| s.as_str()).collect();
        run_ops_code(&refs)
    };
    let hot_key_s = hot_key.to_str().unwrap();
    let funding_s = funding_key.to_str().unwrap();
    let hot_cells_out = || -> String {
        let (code, out) = ops(&["cells", "--secrets", hot_key_s]);
        assert_eq!(code, Some(0), "hot wallet cells failed:\n{out}");
        out
    };

    // 2. Negative guards before any broadcast.
    // --asset cwbtc now exists: passing CKB --outputs for cwbtc (or omitting
    // --count) is refused cleanly instead of a blanket "cwbtc unimplemented" error.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--outputs", "30062", "--tag", "r-neg-cwbtc",
    ]);
    assert!(code != Some(0) && (out.contains("cwbtc") && out.contains("--count")), "cwbtc param scope guard failed:\n{out}");

    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_src.as_str(),
        "--asset", "ckb", "--outputs", "30062", "--tag", "r-neg-self",
    ]);
    assert!(code != Some(0) && out.contains("lock 相同"), "self-lock guard failed:\n{out}");

    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--outputs", "60", "--tag", "r-neg-dust",
    ]);
    assert!(code != Some(0) && out.contains("61 CKB"), "61 CKB output floor failed:\n{out}");

    // Source has 10×50,000 = 500,000 CKB: 10×49,995 = 499,950 leaves < 61 CKB
    // change after fee, so automatic selection must refuse.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--count", "10", "--amount", "49995", "--tag", "r-neg-tight",
    ]);
    assert!(code != Some(0) && out.contains("不足以完成补仓"), "tight change refusal failed:\n{out}");

    // Per-tx --max-fee-ckb cap enforced (100 shannons cap < estimated fee).
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--outputs", "30062,30062", "--max-fee-ckb", "0.000001", "--tag", "r-neg-fee",
    ]);
    assert!(code != Some(0) && out.contains("超过上限"), "max-fee cap failed:\n{out}");

    // 0600 permission enforcement on source --secrets.
    let loose_key = work.join("loose-funding.json");
    std::fs::copy(&funding_key, &loose_key).unwrap();
    std::fs::set_permissions(&loose_key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (code, out) = ops(&[
        "replenish", "--secrets", loose_key.to_str().unwrap(), "--to", addr_hot.as_str(),
        "--outputs", "30062", "--tag", "r-neg-mode",
    ]);
    assert!(code != Some(0), "non-0600 source key must fail:\n{out}");

    // Protected hot-wallet lock checks (prevents cross-hot-wallet no-pause drain).
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--outputs", "30062", "--tag", "r-neg-prot", "--protect-address", addr_src.as_str(),
    ]);
    assert_eq!(code, Some(1), "--protect-address guard failed:\n{out}");
    assert!(out.contains("受保护热钱包"), "expected protected wallet message:\n{out}");

    // Automatic protection from mounted hot-wallet key path via FAUCET_PUDGE_SECRETS
    // (simulates the ops container's mounted secret path pointing at source key).
    let mut env_prot_args: Vec<String> = common.clone();
    env_prot_args.extend(
        ["replenish", "--secrets", funding_s, "--to", addr_hot.as_str(), "--outputs", "30062", "--tag", "r-neg-envprot"]
            .iter().map(|s| s.to_string()),
    );
    let env_prot_out = Command::new(ops_bin())
        .args(&env_prot_args)
        .env("FAUCET_PUDGE_SECRETS", funding_s)
        .output()
        .unwrap();
    let env_prot_text = String::from_utf8_lossy(&env_prot_out.stdout).to_string()
        + &String::from_utf8_lossy(&env_prot_out.stderr);
    assert_eq!(env_prot_out.status.code(), Some(1), "env hot-wallet auto-protection failed:\n{env_prot_text}");
    assert!(env_prot_text.contains("受保护热钱包"));

    // Non-representable 9-decimal amount must be refused (no f64 rounding drift).
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--outputs", "30062.123456789", "--tag", "r-neg-prec",
    ]);
    assert_eq!(code, Some(1), "9-decimal precision guard failed:\n{out}");

    // Huge --min-confirmations (u64::MAX) must not overflow/panic: exit 1 cleanly.
    {
        let mut huge_args = vec![
            "--rpc".to_string(), base.clone(), "--indexer".to_string(), base.clone(),
            "--min-confirmations".to_string(), u64::MAX.to_string(),
            "--evidence-dir".to_string(), evidence.display().to_string(),
        ];
        huge_args.extend(
            ["replenish", "--secrets", funding_s, "--to", addr_hot.as_str(), "--outputs", "30062", "--tag", "r-neg-hugeconf"]
                .iter().map(|s| s.to_string()),
        );
        let refs: Vec<&str> = huge_args.iter().map(|s| s.as_str()).collect();
        let (code, out) = run_ops_code(&refs);
        assert_eq!(code, Some(1), "huge min_confirmations must exit 1 cleanly, not panic:\n{out}");
        assert!(out.contains("不足以完成补仓"));
    }

    let stats = http(port, "GET", "/__stats", None);
    assert_eq!(stats["send_calls"].as_u64(), Some(0), "no negative test may broadcast");

    // 3. Default dry-run: prints plan, persists nothing, claims nothing, sends nothing.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "ckb", "--outputs", "30062,30062,30062,30062", "--tag", "r-dry",
    ]);
    assert_eq!(code, Some(0), "replenish dry-run failed:\n{out}");
    assert!(out.contains("dry-run"), "expected dry-run marker:\n{out}");
    assert!(out.contains(addr_src.as_str()) && out.contains(addr_hot.as_str()),
        "plan must show source signing wallet and target address:\n{out}");
    assert!(!ev("r-dry.json").exists(), "dry-run must not write evidence");
    assert_eq!(pending_entry_count(&evidence), 0, "dry-run must not claim inputs");
    let stats = http(port, "GET", "/__stats", None);
    assert_eq!(stats["send_calls"].as_u64(), Some(0), "dry-run must not broadcast");

    // 4. Immediate `replenish --send` with --count/--amount sugar and NO
    //    --sender-paused-ack (sender is NOT paused): 2 exact 30,062 CKB cells.
    http(port, "POST", "/__control", Some(json!({"auto_confirm": true})));
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "ckb", "--count", "2", "--amount", "30062",
        "--tag", "r-imm", "--send",
    ]);
    assert_eq!(code, Some(0), "replenish --send without ack must succeed:\n{out}");
    assert!(out.contains("已广播"), "expected broadcast marker:\n{out}");

    let (code, out) = ops(&["status", "--tag", "r-imm", "--wait", "60"]);
    assert_eq!(code, Some(0), "r-imm status failed:\n{out}");
    assert!(out.contains("Committed"));
    assert_eq!(pending_entry_count(&evidence), 0, "Committed must auto-clear .pending");

    let ev_imm: Value = serde_json::from_str(&std::fs::read_to_string(ev("r-imm.json")).unwrap()).unwrap();
    assert_eq!(ev_imm["kind"].as_str(), Some("replenish"));
    assert_eq!(ev_imm["asset"].as_str(), Some("ckb"));
    assert_eq!(ev_imm["sent"].as_bool(), Some(true));
    assert_eq!(ev_imm["destination_address"].as_str(), Some(addr_hot.as_str()));
    let imm_tx = ev_imm["tx_hash"].as_str().unwrap().to_string();
    let imm_outs = ev_imm["outputs"].as_array().unwrap();
    assert_eq!(imm_outs.len(), 3, "2 destination outputs + 1 change output");
    assert_eq!(imm_outs.iter().filter(|o| o["lock"] == "destination").count(), 2);
    assert_eq!(imm_outs[2]["lock"].as_str(), Some("self"), "change must go back to source");

    let cells_txt = hot_cells_out();
    assert_eq!(cells_txt.matches("kind=plain").count(), 4, "hot wallet: 2 initial + 2 new cells:\n{cells_txt}");
    let imm_id = imm_tx.trim_start_matches("0x");
    assert!(cells_txt.contains(&format!("{imm_id}:0 ")) && cells_txt.contains("cap=30062.00000000"));
    assert!(cells_txt.contains(&format!("{imm_id}:1 ")));
    assert!(!cells_txt.contains(&format!("{imm_id}:2 ")), "change outpoint must NOT land on hot wallet");

    // Non-replenish `resend` still requires --sender-paused-ack.
    std::fs::write(ev("fake-split.json"), serde_json::to_string_pretty(&json!({
        "tag": "fake-split", "kind": "split", "asset": "ckb", "network": "ckb_testnet",
        "rpc": base, "wallet_address": addr_src, "destination_address": null,
        "inputs": [], "outputs": [], "fee_shannons": 0, "tx_hash": "0x00", "tx_hex": "0x",
        "created_at_unix": 0, "sent": false, "sent_at_unix": null, "last_status": null
    })).unwrap()).unwrap();
    let (code, out) = ops(&["resend", "--tag", "fake-split"]);
    assert_eq!(code, Some(1), "split resend without ack must fail:\n{out}");
    assert!(out.contains("--sender-paused-ack"));

    // 5. Interruption resume: SIGKILL during pre-broadcast pause (after
    //    evidence + .pending claim, before broadcast), then `resend` without
    //    --sender-paused-ack replays the EXACT persisted bytes.
    http(port, "POST", "/__control", Some(json!({"auto_confirm": false})));
    let mut spawn_args: Vec<String> = common.clone();
    spawn_args.extend(
        [
            "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
            "--outputs", "31000,32000,33000", "--tag", "r-kill", "--send",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    let mut child = Command::new(ops_bin())
        .args(&spawn_args)
        .env("FAUCET_OPS_PAUSE_BEFORE_BROADCAST_SECS", "30")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn replenish --send");
    for _ in 0..200 {
        if ev("r-kill.json").exists() && pending_entry_count(&evidence) > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ev("r-kill.json").exists(), "evidence must be persisted before pause");
    let claims_before_kill = pending_entry_count(&evidence);
    assert!(claims_before_kill > 0, "pending claim must exist before pause");
    child.kill().expect("SIGKILL replenish process");
    child.wait().expect("reap SIGKILLed replenish process");

    let ev_kill_raw = std::fs::read_to_string(ev("r-kill.json")).unwrap();
    let ev_kill: Value = serde_json::from_str(&ev_kill_raw).unwrap();
    assert_eq!(ev_kill["sent"].as_bool(), Some(false), "killed before broadcast: sent=false");
    let kill_tx = ev_kill["tx_hash"].as_str().unwrap().to_string();
    let kill_inputs: Vec<&str> = ev_kill["inputs"]
        .as_array().unwrap()
        .iter()
        .map(|c| c["outpoint"].as_str().unwrap())
        .collect();

    let stats = http(port, "GET", "/__stats", None);
    assert_eq!(stats["send_calls"].as_u64(), Some(1), "killed process must not have broadcast");

    let (code, out) = ops(&["status", "--tag", "r-kill", "--wait", "0"]);
    assert_eq!(code, Some(3), "unbroadcast tag status should be pending/unknown (3):\n{out}");

    // Tag anti-overwrite: same tag with different amounts refused, file untouched.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--outputs", "20000,20000", "--tag", "r-kill", "--send",
    ]);
    assert_eq!(code, Some(1), "reusing tag r-kill must fail:\n{out}");
    assert!(out.contains("已存在"));
    let ev_after: Value = serde_json::from_str(&std::fs::read_to_string(ev("r-kill.json")).unwrap()).unwrap();
    assert_eq!(ev_after["tx_hex"], ev_kill["tx_hex"], "signed tx bytes immutable");
    assert_eq!(ev_after["tx_hash"], ev_kill["tx_hash"], "tx_hash immutable");
    assert_eq!(ev_after["inputs"], ev_kill["inputs"]);
    assert_eq!(ev_after["outputs"], ev_kill["outputs"]);
    let stats = http(port, "GET", "/__stats", None);
    assert_eq!(stats["send_calls"].as_u64(), Some(1));

    // `.pending` pre-filter: new tags auto-select ONLY unclaimed source inputs.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--outputs", "40000", "--tag", "r-other",
    ]);
    assert_eq!(code, Some(0), "r-other dry-run failed:\n{out}");
    let input_lines: Vec<&str> = out.lines().filter(|l| l.trim_start().starts_with("输入")).collect();
    assert_eq!(input_lines.len(), 1, "expected 1 fresh input from unclaimed pool:\n{out}");
    for claimed in &kill_inputs {
        assert!(!out.contains(claimed), "claimed input {claimed} must not be auto-selected:\n{out}");
    }

    // Evidence `kind` tamper alone cannot bypass ack for a non-replenish tag,
    // and a replenish evidence whose ledger claims are split/missing kind
    // cannot bypass ack either (must both be replenish).
    let ev_snapshot: Value = serde_json::from_str(&std::fs::read_to_string(ev("r-kill.json")).unwrap()).unwrap();
    let mut ev_tampered = ev_snapshot.clone();
    ev_tampered["kind"] = json!("split");
    std::fs::write(ev("r-kill.json"), serde_json::to_string_pretty(&ev_tampered).unwrap()).unwrap();
    let (code, out) = ops(&["resend", "--tag", "r-kill"]);
    assert_eq!(code, Some(1), "tampered kind=split must require ack:\n{out}");
    assert!(out.contains("--sender-paused-ack"));
    std::fs::write(ev("r-kill.json"), serde_json::to_string_pretty(&ev_snapshot).unwrap()).unwrap();

    let pending_file = {
        let mut found = None;
        for entry in std::fs::read_dir(evidence.join(".pending")).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|s| s.to_str()) == Some("json") {
                let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
                if v.as_object().unwrap().values().any(|e| e["tag"] == "r-kill") {
                    found = Some(p);
                    break;
                }
            }
        }
        found.expect("pending ledger file for r-kill")
    };
    let pending_raw = std::fs::read_to_string(&pending_file).unwrap();
    // (a) Ledger kind recorded as split while evidence kind stays replenish:
    let mut ledger_mut: Value = serde_json::from_str(&pending_raw).unwrap();
    for e in ledger_mut.as_object_mut().unwrap().values_mut() {
        if e["tag"] == "r-kill" {
            e["kind"] = json!("split");
        }
    }
    std::fs::write(&pending_file, serde_json::to_string_pretty(&ledger_mut).unwrap()).unwrap();
    let (code, out) = ops(&["resend", "--tag", "r-kill"]);
    assert_eq!(code, Some(1), "ledger kind=split must block no-ack resend:\n{out}");
    assert!(out.contains("拒绝免 --sender-paused-ack 重播"), "expected ledger-kind guard message:\n{out}");

    // (b) Legacy ledger entry without `kind` field (pre-upgrade claim) also blocks:
    let mut legacy_mut: Value = serde_json::from_str(&pending_raw).unwrap();
    for e in legacy_mut.as_object_mut().unwrap().values_mut() {
        if e["tag"] == "r-kill" {
            e.as_object_mut().unwrap().remove("kind");
        }
    }
    std::fs::write(&pending_file, serde_json::to_string_pretty(&legacy_mut).unwrap()).unwrap();
    let (code, out) = ops(&["resend", "--tag", "r-kill"]);
    assert_eq!(code, Some(1), "legacy claim without kind must block no-ack resend:\n{out}");
    std::fs::write(&pending_file, &pending_raw).unwrap();

    let stats = http(port, "GET", "/__stats", None);
    assert_eq!(stats["send_calls"].as_u64(), Some(1), "no tamper probe may broadcast");

    // Resume by replaying exact persisted bytes — no --sender-paused-ack needed.
    let (code, out) = ops(&["resend", "--tag", "r-kill"]);
    assert_eq!(code, Some(0), "replenish resend without ack failed:\n{out}");
    assert!(out.contains("重播成功"), "expected replay success:\n{out}");

    // Still unconfirmed: occupancy retained until Committed.
    let (code, _) = ops(&["status", "--tag", "r-kill", "--wait", "0"]);
    assert_eq!(code, Some(3), "replenish tx still pending before auto_confirm");
    assert_eq!(pending_entry_count(&evidence), claims_before_kill, "claims kept while pending");

    // Replay the same pending bytes once more (unclear-response retry): the
    // stub must accept it without double-crediting the same outpoints.
    let (code, out) = ops(&["resend", "--tag", "r-kill"]);
    assert_eq!(code, Some(0), "pending resend failed:\n{out}");

    http(port, "POST", "/__control", Some(json!({"auto_confirm": true})));
    let (code, out) = ops(&["status", "--tag", "r-kill", "--wait", "60"]);
    assert_eq!(code, Some(0), "r-kill status after confirm failed:\n{out}");
    assert!(out.contains("Committed"));
    assert_eq!(pending_entry_count(&evidence), 0, "Committed clears all r-kill claims");

    // Target hot wallet gained EXACTLY N cells per replenish tx (replay did NOT
    // double-credit outputs despite two send_transaction calls for r-kill).
    let cells_txt = hot_cells_out();
    assert_eq!(cells_txt.matches("kind=plain").count(), 7, "hot wallet: 2 initial + 2 + 3 cells:\n{cells_txt}");
    let kill_id = kill_tx.trim_start_matches("0x");
    for (idx, cap) in [(0, "31000.00000000"), (1, "32000.00000000"), (2, "33000.00000000")] {
        let line = cells_txt
            .lines()
            .find(|l| l.contains(&format!("{kill_id}:{idx} ")))
            .unwrap_or_else(|| panic!("missing target cell {kill_id}:{idx}:\n{cells_txt}"));
        assert!(line.contains(&format!("cap={cap}")), "wrong capacity for {kill_id}:{idx}: {line}");
        assert!(line.contains("kind=plain") && line.contains("spendable=true"), "bad cell kind/state: {line}");
    }
    assert!(!cells_txt.contains(&format!("{kill_id}:3 ")), "r-kill change must stay on source wallet");

    // Change outpoints must actually arrive back on the SOURCE funding wallet
    // with the exact remaining capacity recorded in evidence.
    let (code, src_cells_txt) = ops(&["cells", "--secrets", funding_s]);
    assert_eq!(code, Some(0), "source wallet cells failed:\n{src_cells_txt}");
    for (tx_id, out_idx, ev_val) in [(imm_id, 2usize, &ev_imm), (kill_id, 3usize, &ev_kill)] {
        let change_shannons = ev_val["outputs"][out_idx]["capacity_shannons"].as_u64().unwrap();
        // Pure integer shannons formatting (no float conversion at all).
        let expect_cap = format!(
            "cap={}.{:08}",
            change_shannons / 100_000_000,
            change_shannons % 100_000_000
        );
        let line = src_cells_txt
            .lines()
            .find(|l| l.contains(&format!("{tx_id}:{out_idx} ")))
            .unwrap_or_else(|| panic!("missing change cell {tx_id}:{out_idx} on source wallet:\n{src_cells_txt}"));
        assert!(line.contains(&expect_cap) && line.contains("kind=plain"),
            "source change capacity mismatch: expected {expect_cap}, got {line}");
    }

    // Fee / capacity conservation from BOTH evidence and stub bookkeeping.
    let stats = http(port, "GET", "/__stats", None);
    let txs = stats["transactions"].as_array().unwrap();
    for (tx_hash, ev_val, expected_sends) in [
        (imm_tx.as_str(), &ev_imm, 1usize),
        (kill_tx.as_str(), &ev_kill, 2usize),
    ] {
        let matching: Vec<&Value> = txs.iter().filter(|t| t["tx_hash"].as_str() == Some(tx_hash)).collect();
        assert_eq!(matching.len(), expected_sends, "unexpected send count for {tx_hash}");
        for t in &matching {
            assert_eq!(t["tx_hex"].as_str(), ev_val["tx_hex"].as_str(),
                "every replay (incl. resend) must broadcast EXACT persisted tx_hex bytes");
        }
        let t = matching[0];
        let fee = ev_val["fee_shannons"].as_u64().unwrap();
        assert!(fee > 0 && fee <= 1_000_000, "fee {fee} outside (0, 0.01 CKB]");
        assert_eq!(t["fee_shannons"].as_u64(), Some(fee), "stub fee must equal evidence fee");
        let in_cap = ev_val["inputs"].as_array().unwrap().iter().map(|c| c["capacity_shannons"].as_u64().unwrap()).sum::<u64>();
        let out_cap = ev_val["outputs"].as_array().unwrap().iter().map(|c| c["capacity_shannons"].as_u64().unwrap()).sum::<u64>();
        assert_eq!(in_cap, out_cap + fee, "evidence capacity conservation");
        assert_eq!(t["input_capacity_shannons"].as_u64(), Some(in_cap), "stub input capacity matches verified inputs");
        assert_eq!(t["output_capacity_shannons"].as_u64(), Some(out_cap), "stub output capacity conservation");
        assert_eq!(t["input_token_base"].as_u64(), Some(0));
        assert_eq!(t["output_token_base"].as_u64(), Some(0));
    }
    assert_eq!(stats["wallets"]["ckb"]["unspent_cells"].as_u64(), Some(7));
    let expected_hot_cap: u64 = (2 * 100_000 + 2 * 30_062 + 31_000 + 32_000 + 33_000) * 100_000_000;
    assert_eq!(stats["wallets"]["ckb"]["unspent_capacity_shannons"].as_u64(), Some(expected_hot_cap));

    // 6. `release` closed loop: rejected/pending replenish keeps claims until
    //    explicit release; after release, `resend` is refused.
    http(port, "POST", "/__control", Some(json!({"auto_confirm": false})));
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--outputs", "25000,25000", "--tag", "r-rel", "--send",
    ]);
    assert_eq!(code, Some(0), "r-rel --send failed:\n{out}");
    assert!(pending_entry_count(&evidence) > 0, "r-rel pending claims recorded");

    http(port, "POST", "/__control", Some(json!({"report_rejected": true})));
    let (code, out) = ops(&["status", "--tag", "r-rel", "--wait", "0"]);
    assert_eq!(code, Some(4), "rejected status exit code 4 expected:\n{out}");
    assert!(pending_entry_count(&evidence) > 0, "Rejected keeps occupancy until manual review");

    // Make r-imm genuinely Committed on stub (report_rejected=false, auto_confirm=true)
    // BEFORE the hash-tamper probe: an unguarded status would see r-imm's
    // Committed status and wrongly clear r-rel's pending claims.
    http(port, "POST", "/__control", Some(json!({"report_rejected": false, "auto_confirm": true})));

    // Tampering ev.tx_hash to point at ANOTHER transaction must NOT let
    // `status` clear this tag's in-flight claims (local raw-hash binding).
    let ev_rel_raw = std::fs::read_to_string(ev("r-rel.json")).unwrap();
    let mut ev_rel_tamper: Value = serde_json::from_str(&ev_rel_raw).unwrap();
    ev_rel_tamper["tx_hash"] = ev_imm["tx_hash"].clone();
    std::fs::write(ev("r-rel.json"), serde_json::to_string_pretty(&ev_rel_tamper).unwrap()).unwrap();
    let claims_before_status_tamper = pending_entry_count(&evidence);
    let (code, out) = ops(&["status", "--tag", "r-rel", "--wait", "0"]);
    assert_eq!(code, Some(1), "tampered ev.tx_hash must fail local identity check:\n{out}");
    assert!(out.contains("不符"), "expected hash mismatch error:\n{out}");
    assert_eq!(pending_entry_count(&evidence), claims_before_status_tamper, "claims must survive tampered status");
    std::fs::write(ev("r-rel.json"), &ev_rel_raw).unwrap();

    let (code, out) = ops(&["release", "--tag", "r-rel", "--confirm"]);
    assert_eq!(code, Some(0), "release failed:\n{out}");
    assert_eq!(pending_entry_count(&evidence), 0, "release clears r-rel claims");

    let (code, out) = ops(&["resend", "--tag", "r-rel"]);
    assert_eq!(code, Some(1), "resend after release must fail:\n{out}");
    assert!(out.contains("不在待定台账"));

    // r-rel was also committed when auto_confirm was toggled on above, and
    // `release` still prevents replaying its bytes (no pending claim left).
    let stats = http(port, "GET", "/__stats", None);
    assert_eq!(stats["wallets"]["ckb"]["unspent_cells"].as_u64(), Some(9));

    drop(stub);
    let _ = std::fs::remove_dir_all(&work);
}

/// Full cWBTC token replenish loop against pudge_stub:
/// unit separation, negative guards, dry-run zero side effects, --send with
/// no ack and no hot-wallet key passed, exact N token cells on target +
/// token/plain change back on source, SIGKILL interruption -> exact-byte
/// resend without double credit, evidence/ledger kind & asset tamper
/// fail-closed, tag anti-overwrite, release, and token/cap/fee conservation.
#[test]
fn ops_replenish_cwbtc_against_stub() {
    use std::os::unix::fs::PermissionsExt;

    let work = std::env::temp_dir().join(format!("faucet-ops-cwbtc-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).unwrap();
    let keys = work.join("keys");
    std::fs::create_dir_all(&keys).unwrap();

    let gen = Command::new(stub_bin())
        .arg("--gen-synthetic-keys")
        .arg(&keys)
        .output()
        .unwrap();
    assert!(gen.status.success(), "gen-synthetic-keys failed");
    // Target hot wallet = stub `ckb` lock (receives cWBTC token cells);
    // external source funding wallet = stub `cwbtc` lock (seeded with tokens
    // + plain CKB). Only the funding key is mounted/passed to replenish.
    let funding_key = work.join("funding.json");
    std::fs::copy(keys.join("cwbtc-hot.json"), &funding_key).unwrap();
    std::fs::set_permissions(&funding_key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let hot_key_for_readonly_cells = keys.join("ckb-hot.json");
    let addr_hot = read_address(&hot_key_for_readonly_cells);
    let addr_src = read_address(&funding_key);
    assert_ne!(addr_hot, addr_src);

    // Source: 4 x (150 cWBTC @ 200 CKB) token cells + 8 x 50,000 CKB plain cells.
    let port = free_port();
    let stub = ProcGuard(
        Command::new(stub_bin())
            .arg("--addr")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--ckb-address")
            .arg(&addr_hot)
            .arg("--cwbtc-address")
            .arg(&addr_src)
            .arg("--ckb-cells")
            .arg("2")
            .arg("--ckb-capacity-ckb")
            .arg("100000")
            .arg("--cwbtc-token-cells")
            .arg("4")
            .arg("--cwbtc-token-amount-base")
            .arg("15000000000")
            .arg("--cwbtc-token-capacity-ckb")
            .arg("200")
            .arg("--cwbtc-plain-cells")
            .arg("8")
            .arg("--cwbtc-plain-capacity-ckb")
            .arg("50000")
            .arg("--no-auto-confirm")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    for _ in 0..100 {
        if std::panic::catch_unwind(|| TcpStream::connect(("127.0.0.1", port)).is_ok())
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
    let ops = |extra: &[&str]| -> (Option<i32>, String) {
        let mut v = common.clone();
        v.extend(extra.iter().map(|s| s.to_string()));
        let refs: Vec<&str> = v.iter().map(|s| s.as_str()).collect();
        run_ops_code(&refs)
    };
    let funding_s = funding_key.to_str().unwrap();
    let hot_read_s = hot_key_for_readonly_cells.to_str().unwrap();

    // 1. Negative guards (all before any broadcast).
    // 1a. Token denomination insufficient (needs 10x100=1000 cWBTC > 600 pool).
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "10", "--token-amount", "100", "--cell-capacity", "200",
        "--tag", "c-neg-token-short",
    ]);
    assert_eq!(code, Some(1), "token shortfall must exit 1:\n{out}");
    assert!(out.contains("cWBTC 代币不足"), "expected token shortage message:\n{out}");

    // 1b. Plain CKB capacity insufficient to fund target cell capacities.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "900000",
        "--tag", "c-neg-cap-short",
    ]);
    assert_eq!(code, Some(1), "capacity shortfall must exit 1:\n{out}");
    assert!(out.contains("容量不足"), "expected plain capacity shortage message:\n{out}");

    // 1c. Target cell CKB capacity below 146 CKB minimum occupied capacity.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "145.99999999",
        "--tag", "c-neg-dust",
    ]);
    assert_eq!(code, Some(1), "dust cell capacity must exit 1:\n{out}");
    assert!(out.contains("146 CKB"), "expected 146 CKB minimum message:\n{out}");

    // 1d. Precision / scientific notation / u64 overflow on token amount.
    for bad_tok in ["100.123456789", "1e2", "0", "184467440737.09551616"] {
        let (code, _) = ops(&[
            "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
            "--asset", "cwbtc", "--count", "1", "--token-amount", bad_tok, "--cell-capacity", "200",
            "--tag", "c-neg-prec",
        ]);
        assert_eq!(code, Some(1), "bad token amount {bad_tok} must be rejected");
    }

    // 1e. Parameter cross-confusion (CKB --outputs for cwbtc / token params for ckb).
    let (code, _) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--outputs", "200", "--tag", "c-neg-mix1",
    ]);
    assert_eq!(code, Some(1));
    // Missing --count on cwbtc must explain --count (not a confusing --outputs missing error).
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--token-amount", "100", "--cell-capacity", "200", "--tag", "c-neg-nocount",
    ]);
    assert_eq!(code, Some(1), "missing --count for cwbtc must exit 1:\n{out}");
    assert!(out.contains("--count") && !out.contains("--outputs <OUTPUTS>"), "error must guide --count clearly:\n{out}");
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "ckb", "--count", "1", "--token-amount", "100", "--tag", "c-neg-mix2",
    ]);
    assert_eq!(code, Some(1), "ckb + --token-amount must fail:\n{out}");

    // 1f. Fee hard cap and non-0600 key mode.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "200",
        "--max-fee-ckb", "0.000001", "--tag", "c-neg-fee",
    ]);
    assert_eq!(code, Some(1), "max-fee cap must fail:\n{out}");
    assert!(out.contains("超过上限"));
    let loose_key = work.join("loose-funding.json");
    std::fs::copy(&funding_key, &loose_key).unwrap();
    std::fs::set_permissions(&loose_key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (code, _) = ops(&[
        "replenish", "--secrets", loose_key.to_str().unwrap(), "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "200",
        "--tag", "c-neg-mode",
    ]);
    assert_eq!(code, Some(1), "non-0600 source key must fail");

    // 1g. Self-transfer, --protect-address, hot-wallet secret as source via
    // explicit protect and via env auto-protection (hot key used as --secrets).
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_src.as_str(),
        "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "200",
        "--tag", "c-neg-self",
    ]);
    assert_eq!(code, Some(1), "self transfer must fail:\n{out}");
    assert!(out.contains("lock 相同"));
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "200",
        "--tag", "c-neg-prot", "--protect-address", addr_src.as_str(),
    ]);
    assert_eq!(code, Some(1));
    assert!(out.contains("受保护热钱包"), "{out}");
    let (code, _) = ops(&[
        "replenish", "--secrets", hot_read_s, "--to", addr_src.as_str(),
        "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "200",
        "--tag", "c-neg-hotkey", "--protect-address", addr_hot.as_str(),
    ]);
    assert_eq!(code, Some(1), "hot wallet key as --secrets with protect-address must fail");
    let env_prot = Command::new(ops_bin())
        .args([
            "--rpc", base.as_str(), "--indexer", base.as_str(), "--evidence-dir", evidence.to_str().unwrap(),
            "replenish", "--secrets", hot_read_s, "--to", addr_src.as_str(),
            "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "200",
            "--tag", "c-neg-env-hotkey",
        ])
        .env("FAUCET_PUDGE_SECRETS", hot_read_s)
        .output()
        .unwrap();
    assert_eq!(env_prot.status.code(), Some(1), "hot wallet key auto-protected from FAUCET_PUDGE_SECRETS must fail as source");

    let stats = http(port, "GET", "/__stats", None);
    assert_eq!(stats["send_calls"].as_u64(), Some(0), "no negative probe may broadcast");
    assert_eq!(pending_entry_count(&evidence), 0);

    // 2. Dry-run: prints separated units, zero evidence, zero claims, zero sends.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "3", "--token-amount", "100", "--cell-capacity", "200",
        "--tag", "cw-dry",
    ]);
    assert_eq!(code, Some(0), "cwbtc dry-run failed:\n{out}");
    assert!(out.contains("cWBTC 补仓规格") && out.contains("100.00000000 cWBTC") && out.contains("200.00000000 CKB"),
        "dry-run must separate cWBTC token unit from CKB capacity unit:\n{out}");
    assert!(out.contains("选币池摘要"), "dry-run must print selection/skip summary:\n{out}");
    assert!(out.contains("dry-run"));
    assert!(!ev("cw-dry.json").exists(), "dry-run must not write evidence");
    assert_eq!(pending_entry_count(&evidence), 0, "dry-run must not write .pending claims");
    let stats = http(port, "GET", "/__stats", None);
    assert_eq!(stats["send_calls"].as_u64(), Some(0), "dry-run must not broadcast");

    // 3. Main --send WITHOUT --sender-paused-ack and without hot-wallet key
    // passed to the command: N=3 x (100 cWBTC @ 200 CKB), plain CKB change only.
    http(port, "POST", "/__control", Some(json!({"auto_confirm": true})));
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "3", "--token-amount", "100", "--cell-capacity", "200",
        "--tag", "cw-main", "--send",
    ]);
    assert_eq!(code, Some(0), "cwbtc --send must succeed without ack:\n{out}");
    let (code, out) = ops(&["status", "--tag", "cw-main", "--wait", "60"]);
    assert_eq!(code, Some(0), "cw-main not committed:\n{out}");
    assert!(out.contains("Committed"));
    assert_eq!(pending_entry_count(&evidence), 0, "Committed clears .pending");

    let ev_main: Value = serde_json::from_str(&std::fs::read_to_string(ev("cw-main.json")).unwrap()).unwrap();
    assert_eq!(ev_main["kind"].as_str(), Some("replenish"));
    assert_eq!(ev_main["asset"].as_str(), Some("cwbtc"));
    assert_eq!(ev_main["sent"].as_bool(), Some(true));
    let main_hash = ev_main["tx_hash"].as_str().unwrap().to_string();
    let main_id = main_hash.trim_start_matches("0x").to_string();
    let main_fee = ev_main["fee_shannons"].as_u64().unwrap();
    assert!(main_fee > 0 && main_fee <= 1_000_000);
    let main_outs = ev_main["outputs"].as_array().unwrap();
    assert_eq!(main_outs.len(), 4, "3 dest token + 1 plain change");
    for i in 0..3 {
        assert_eq!(main_outs[i]["lock"].as_str(), Some("destination"));
        assert_eq!(main_outs[i]["token_base"].as_u64(), Some(10_000_000_000));
        assert_eq!(main_outs[i]["capacity_shannons"].as_u64(), Some(200 * 100_000_000));
    }
    assert_eq!(main_outs[3]["lock"].as_str(), Some("self"));
    assert_eq!(main_outs[3]["token_base"], Value::Null);

    // Verify on-chain (stub) target hot wallet cells via `cells` CLI.
    let (code, hot_cells) = ops(&["cells", "--secrets", hot_read_s]);
    assert_eq!(code, Some(0), "hot cells failed:\n{hot_cells}");
    assert_eq!(hot_cells.matches("kind=cWBTC").count(), 3, "target hot wallet must gain exactly 3 token cells:\n{hot_cells}");
    for i in 0..3 {
        let line = hot_cells.lines().find(|l| l.contains(&format!("{main_id}:{i} ")))
            .unwrap_or_else(|| panic!("missing target token cell {main_id}:{i}:\n{hot_cells}"));
        assert!(line.contains("cap=200.00000000") && line.contains("token=10000000000") && line.contains("kind=cWBTC"),
            "target token cell fields wrong: {line}");
    }
    assert!(!hot_cells.contains(&format!("{main_id}:3 ")), "plain change must NOT go to target hot wallet");

    // Source change cell `<main_id>:3` on source with exact remaining capacity.
    let (code, src_cells) = ops(&["cells", "--secrets", funding_s]);
    assert_eq!(code, Some(0), "src cells failed:\n{src_cells}");
    let main_change_cap = main_outs[3]["capacity_shannons"].as_u64().unwrap();
    let expected_cap_str = format!("cap={}.{:08}", main_change_cap / 100_000_000, main_change_cap % 100_000_000);
    let chg_line = src_cells.lines().find(|l| l.contains(&format!("{main_id}:3 ")))
        .unwrap_or_else(|| panic!("missing source plain change {main_id}:3:\n{src_cells}"));
    assert!(chg_line.contains(&expected_cap_str) && chg_line.contains("kind=plain"), "plain change mismatch: {chg_line}");

    // Stub bookkeeping for cw-main: token & capacity conservation, exact tx_hex.
    let stats = http(port, "GET", "/__stats", None);
    let txs = stats["transactions"].as_array().unwrap();
    let m_txs: Vec<&Value> = txs.iter().filter(|t| t["tx_hash"].as_str() == Some(main_hash.as_str())).collect();
    assert_eq!(m_txs.len(), 1);
    assert_eq!(m_txs[0]["input_token_base"].as_u64(), Some(30_000_000_000));
    assert_eq!(m_txs[0]["output_token_base"].as_u64(), Some(30_000_000_000));
    assert_eq!(m_txs[0]["fee_shannons"].as_u64(), Some(main_fee));
    assert_eq!(m_txs[0]["tx_hex"].as_str(), ev_main["tx_hex"].as_str());
    assert_eq!(ev_main["inputs"].as_array().unwrap().len(), 3, "2 token inputs + 1 plain input");

    // 4. Token-change case + SIGKILL interruption + tamper fail-closed + resend.
    http(port, "POST", "/__control", Some(json!({"auto_confirm": false})));
    let mut spawn_args: Vec<String> = common.clone();
    spawn_args.extend(
        [
            "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
            "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "200",
            "--tag", "cw-tchg", "--send",
        ].iter().map(|s| s.to_string()),
    );
    let mut child = Command::new(ops_bin())
        .args(&spawn_args)
        .env("FAUCET_OPS_PAUSE_BEFORE_BROADCAST_SECS", "30")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cwbtc replenish --send");
    for _ in 0..200 {
        if ev("cw-tchg.json").exists() && pending_entry_count(&evidence) > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ev("cw-tchg.json").exists(), "evidence must be persisted before broadcast");
    assert!(pending_entry_count(&evidence) > 0, ".pending claim must exist before broadcast");
    child.kill().expect("SIGKILL cw-tchg process");
    child.wait().expect("reap cw-tchg");

    let ev_tchg_raw = std::fs::read_to_string(ev("cw-tchg.json")).unwrap();
    let ev_tchg: Value = serde_json::from_str(&ev_tchg_raw).unwrap();
    assert_eq!(ev_tchg["sent"].as_bool(), Some(false));
    let tchg_hash = ev_tchg["tx_hash"].as_str().unwrap().to_string();
    let tchg_id = tchg_hash.trim_start_matches("0x").to_string();
    let tchg_outs = ev_tchg["outputs"].as_array().unwrap();
    assert_eq!(tchg_outs.len(), 3, "1 dest token + 1 token change + 1 plain change");
    assert_eq!(tchg_outs[1]["lock"].as_str(), Some("self"));
    assert_eq!(tchg_outs[1]["token_base"].as_u64(), Some(5_000_000_000), "50 cWBTC token change");
    assert!(tchg_outs[1]["capacity_shannons"].as_u64().unwrap() >= 14_600_000_000);
    assert_eq!(tchg_outs[2]["lock"].as_str(), Some("self"));
    assert_eq!(tchg_outs[2]["token_base"], Value::Null);
    let send_calls_before = http(port, "GET", "/__stats", None)["send_calls"].as_u64().unwrap();
    assert_eq!(send_calls_before, 1, "killed process must not broadcast cw-tchg");

    // Tag anti-overwrite.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "1", "--token-amount", "120", "--cell-capacity", "200",
        "--tag", "cw-tchg", "--send",
    ]);
    assert_eq!(code, Some(1), "tag overwrite must fail");
    assert!(out.contains("已存在"), "expected 已存在, got:\n{out}");
    assert_eq!(std::fs::read_to_string(ev("cw-tchg.json")).unwrap(), ev_tchg_raw, "tag evidence bytes untouched");

    // `.pending` pre-filter: new dry-run must not select cw-tchg's claimed inputs.
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "200",
        "--tag", "cw-other-dry",
    ]);
    assert_eq!(code, Some(0), "other dry-run failed:\n{out}");
    for c in ev_tchg["inputs"].as_array().unwrap() {
        let id = c["outpoint"].as_str().unwrap();
        for line in out.lines().filter(|l| l.trim_start().starts_with("输入")) {
            assert!(!line.contains(id), "claimed input {id} must not be re-selected:\n{out}");
        }
    }

    // Tamper (a): evidence kind -> split must require --sender-paused-ack.
    let mut tamper_kind: Value = serde_json::from_str(&ev_tchg_raw).unwrap();
    tamper_kind["kind"] = json!("split");
    std::fs::write(ev("cw-tchg.json"), serde_json::to_string_pretty(&tamper_kind).unwrap()).unwrap();
    let (code, out) = ops(&["resend", "--tag", "cw-tchg"]);
    assert_eq!(code, Some(1));
    assert!(out.contains("--sender-paused-ack"), "kind tamper must require ack:\n{out}");
    std::fs::write(ev("cw-tchg.json"), &ev_tchg_raw).unwrap();

    // Tamper (b): evidence asset -> ckb (kind stays replenish) must fail closed
    // at consistency binding before any broadcast (cannot bypass by switching asset).
    let mut tamper_asset: Value = serde_json::from_str(&ev_tchg_raw).unwrap();
    tamper_asset["asset"] = json!("ckb");
    std::fs::write(ev("cw-tchg.json"), serde_json::to_string_pretty(&tamper_asset).unwrap()).unwrap();
    let (code, out) = ops(&["resend", "--tag", "cw-tchg"]);
    assert_eq!(code, Some(1), "asset flip cwbtc->ckb on replenish evidence must fail closed:\n{out}");
    assert!(out.contains("asset"), "expected asset consistency error:\n{out}");
    // Also unknown asset string.
    tamper_asset["asset"] = json!("usdt");
    std::fs::write(ev("cw-tchg.json"), serde_json::to_string_pretty(&tamper_asset).unwrap()).unwrap();
    let (code, _) = ops(&["resend", "--tag", "cw-tchg"]);
    assert_eq!(code, Some(1));
    std::fs::write(ev("cw-tchg.json"), &ev_tchg_raw).unwrap();

    // Tamper (c): ledger kind -> split, and legacy missing kind, both block no-ack resend.
    let pending_file = {
        let mut found = None;
        for entry in std::fs::read_dir(evidence.join(".pending")).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|s| s.to_str()) == Some("json") {
                let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
                if v.as_object().unwrap().values().any(|e| e["tag"] == "cw-tchg") {
                    found = Some(p);
                    break;
                }
            }
        }
        found.expect("pending ledger for cw-tchg")
    };
    let pending_raw = std::fs::read_to_string(&pending_file).unwrap();
    let mut ledger_split: Value = serde_json::from_str(&pending_raw).unwrap();
    for e in ledger_split.as_object_mut().unwrap().values_mut() {
        if e["tag"] == "cw-tchg" {
            e["kind"] = json!("split");
        }
    }
    std::fs::write(&pending_file, serde_json::to_string_pretty(&ledger_split).unwrap()).unwrap();
    let (code, out) = ops(&["resend", "--tag", "cw-tchg"]);
    assert_eq!(code, Some(1));
    assert!(out.contains("拒绝免 --sender-paused-ack 重播"), "{out}");

    let mut ledger_legacy: Value = serde_json::from_str(&pending_raw).unwrap();
    for e in ledger_legacy.as_object_mut().unwrap().values_mut() {
        if e["tag"] == "cw-tchg" {
            e.as_object_mut().unwrap().remove("kind");
        }
    }
    std::fs::write(&pending_file, serde_json::to_string_pretty(&ledger_legacy).unwrap()).unwrap();
    let (code, _) = ops(&["resend", "--tag", "cw-tchg"]);
    assert_eq!(code, Some(1), "legacy ledger entry without kind must block no-ack resend");
    std::fs::write(&pending_file, &pending_raw).unwrap();

    assert_eq!(http(port, "GET", "/__stats", None)["send_calls"].as_u64(), Some(send_calls_before),
        "no tamper probe may broadcast");

    // Exact-byte resend twice (unclear response retry): same tx_hex, no double credit.
    for _ in 0..2 {
        let (code, out) = ops(&["resend", "--tag", "cw-tchg"]);
        assert_eq!(code, Some(0), "cw-tchg no-ack resend failed:\n{out}");
        assert!(out.contains("重播成功"));
    }
    let (code, out) = ops(&["status", "--tag", "cw-tchg", "--wait", "0"]);
    assert_eq!(code, Some(3), "pending before auto_confirm: {out}");
    http(port, "POST", "/__control", Some(json!({"auto_confirm": true})));
    let (code, out) = ops(&["status", "--tag", "cw-tchg", "--wait", "60"]);
    assert_eq!(code, Some(0), "cw-tchg not committed:\n{out}");
    assert!(out.contains("Committed"));
    assert_eq!(pending_entry_count(&evidence), 0);

    // Target gained exactly ONE more token cell from cw-tchg (index 0 only).
    let (code, hot_cells) = ops(&["cells", "--secrets", hot_read_s]);
    assert_eq!(code, Some(0));
    assert_eq!(hot_cells.matches("kind=cWBTC").count(), 4, "target must have 3+1=4 token cells total despite 2 resends:\n{hot_cells}");
    let t_line = hot_cells.lines().find(|l| l.contains(&format!("{tchg_id}:0 "))).expect("target cw-tchg:0 cell");
    assert!(t_line.contains("cap=200.00000000") && t_line.contains("token=10000000000") && t_line.contains("kind=cWBTC"), "{t_line}");
    assert!(!hot_cells.contains(&format!("{tchg_id}:1 ")) && !hot_cells.contains(&format!("{tchg_id}:2 ")),
        "neither token change nor plain change may land on target");

    // Source gained BOTH token change (50 cWBTC @ 146 CKB) and plain change back on itself.
    let (code, src_cells) = ops(&["cells", "--secrets", funding_s]);
    assert_eq!(code, Some(0));
    let t_chg_cap = tchg_outs[1]["capacity_shannons"].as_u64().unwrap();
    let p_chg_cap = tchg_outs[2]["capacity_shannons"].as_u64().unwrap();
    let tc_line = src_cells.lines().find(|l| l.contains(&format!("{tchg_id}:1 "))).expect("token change on source");
    assert!(tc_line.contains("kind=cWBTC") && tc_line.contains("token=5000000000")
        && tc_line.contains(&format!("cap={}.{:08}", t_chg_cap / 100_000_000, t_chg_cap % 100_000_000)), "token change mismatch: {tc_line}");
    let pc_line = src_cells.lines().find(|l| l.contains(&format!("{tchg_id}:2 "))).expect("plain change on source");
    assert!(pc_line.contains("kind=plain") && pc_line.contains(
        &format!("cap={}.{:08}", p_chg_cap / 100_000_000, p_chg_cap % 100_000_000)), "plain change mismatch: {pc_line}");
    // Remaining source token balance = 600 initial - 300 (cw-main) - 100 (cw-tchg) = 200 cWBTC.
    let src_remaining_tok: u64 = src_cells.lines()
        .filter(|l| l.contains("kind=cWBTC"))
        .map(|l| {
            let tok_field = l.split_whitespace().find(|w| w.starts_with("token=")).unwrap();
            tok_field.trim_start_matches("token=").parse::<u64>().unwrap()
        })
        .sum();
    assert_eq!(src_remaining_tok, 20_000_000_000, "source remaining token = 1x150 + 50 change = 200 cWBTC:\n{src_cells}");

    // Stub tx bookkeeping: exact tx_hex for every send of cw-tchg, conservation.
    let stats = http(port, "GET", "/__stats", None);
    let txs = stats["transactions"].as_array().unwrap();
    let t_matches: Vec<&Value> = txs.iter().filter(|t| t["tx_hash"].as_str() == Some(tchg_hash.as_str())).collect();
    assert_eq!(t_matches.len(), 2, "killed before broadcast (0 sends) + 2 resends = 2 sends:\n{txs:?}");
    for t in &t_matches {
        assert_eq!(t["tx_hex"].as_str(), ev_tchg["tx_hex"].as_str(), "resend must replay exact persisted bytes");
        assert_eq!(t["input_token_base"].as_u64(), t["output_token_base"].as_u64());
        assert_eq!(t["input_token_base"].as_u64(), Some(15_000_000_000));
        assert_eq!(t["input_capacity_shannons"].as_u64().unwrap(), t["output_capacity_shannons"].as_u64().unwrap() + t["fee_shannons"].as_u64().unwrap());
    }
    assert_eq!(t_matches[0]["fee_shannons"].as_u64(), ev_tchg["fee_shannons"].as_u64());

    // 5. release closed loop for a cwbtc replenish tag.
    http(port, "POST", "/__control", Some(json!({"auto_confirm": false})));
    let (code, out) = ops(&[
        "replenish", "--secrets", funding_s, "--to", addr_hot.as_str(),
        "--asset", "cwbtc", "--count", "1", "--token-amount", "100", "--cell-capacity", "200",
        "--tag", "cw-rel", "--send",
    ]);
    assert_eq!(code, Some(0), "cw-rel --send failed:\n{out}");
    assert!(pending_entry_count(&evidence) > 0);
    let (code, _) = ops(&["release", "--tag", "cw-rel"]); // missing --confirm
    assert_eq!(code, Some(1));
    let (code, out) = ops(&["release", "--tag", "cw-rel", "--confirm"]);
    assert_eq!(code, Some(0), "cw-rel release failed:\n{out}");
    assert_eq!(pending_entry_count(&evidence), 0);
    let (code, out) = ops(&["resend", "--tag", "cw-rel"]);
    assert_eq!(code, Some(1));
    assert!(out.contains("不在待定台账"));

    drop(stub);
    let _ = std::fs::remove_dir_all(&work);
}
