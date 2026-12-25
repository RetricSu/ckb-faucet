//! Binary-level startup contract for the standard (real-only) `faucet`
//! binary: missing configuration, mock-only flags and legacy mock databases
//! must exit non-zero with a clear error instead of starting a mock server
//! or attaching real disbursement to an untrusted database.

#![cfg(not(feature = "local-mock"))]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use ckb_types::prelude::*;
use serde_json::{json, Value};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_faucet")
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

#[test]
fn missing_db_or_secrets_exits_instead_of_starting_mock() {
    let out = Command::new(bin()).env_clear().output().unwrap();
    assert!(!out.status.success(), "bare startup must fail closed");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("explicit dedicated --db"), "unexpected: {err}");

    let out = Command::new(bin())
        .env_clear()
        .args(["--db", "/tmp/should-not-be-used.db"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--pudge-secrets"), "unexpected: {err}");

    // Explicitly disabling real mode or passing mock-only knobs is refused.
    let out = Command::new(bin())
        .env_clear()
        .env("FAUCET_DB", "/tmp/should-not-be-used.db")
        .env("FAUCET_PUDGE_SECRETS", "/tmp/nonexistent-key.json")
        .env("FAUCET_REAL_CKB", "false")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("FAUCET_REAL_CKB=false"));

    for flag in ["--mock-seed", "--mock-ckb-inputs", "--sender-confirm-ms"] {
        let out = Command::new(bin())
            .env_clear()
            .args([flag, "1"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("local-mock"));
    }

    let help = Command::new(bin()).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(!help.to_ascii_lowercase().contains("mock"), "prod --help leaked mock: {help}");
}

fn write_key(dir: &std::path::Path, name: &str, seed: u8) -> std::path::PathBuf {
    use secp256k1::SecretKey;
    let key = SecretKey::from_slice(&[seed; 32]).unwrap();
    let pubkey = secp256k1::PublicKey::from_secret_key(&ckb_sdk::SECP256K1, &key);
    let hash160 = ckb_hash::blake2b_256(&pubkey.serialize()[..])[..20].to_vec();
    let lock = ckb_types::packed::Script::new_builder()
        .code_hash(ckb_sdk::constants::SIGHASH_TYPE_HASH.pack())
        .hash_type(ckb_types::core::ScriptHashType::Type)
        .args(ckb_types::bytes::Bytes::from(hash160).pack())
        .build();
    let address = faucet::pudge_cwbtc::pudge_address_of_lock(&lock);
    let path = dir.join(name);
    std::fs::write(
        &path,
        json!({
            "private_key": format!("0x{}", key.secret_bytes().iter().map(|b| format!("{b:02x}")).collect::<String>()),
            "address": address,
        })
        .to_string(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    path
}

/// Minimal genesis block satisfying `DefaultCellDepResolver::from_genesis`
/// (sighash system script at genesis tx[1] output[1]).
fn stub_genesis_block() -> Value {
    let script =
        json!({"code_hash": format!("0x{}", "00".repeat(32)), "hash_type": "type", "args": "0x"});
    let cell = |t: Value| json!({"capacity": "0x0", "lock": script, "type": t});
    let tx = |outputs: Vec<Value>| {
        json!({
            "hash": format!("0x{}", "55".repeat(32)), "version": "0x0", "cell_deps": [], "header_deps": [],
            "inputs": [{"previous_output": {"tx_hash": format!("0x{}", "00".repeat(32)), "index": "0xffffffff"}, "since": "0x0"}],
            "outputs": outputs, "outputs_data": ["0x", "0x"], "witnesses": []
        })
    };
    json!({
        "header": {
            "hash": format!("0x{}", "44".repeat(32)), "version": "0x0", "compact_target": "0x1", "timestamp": "0x0", "number": "0x0",
            "epoch": "0x0", "parent_hash": format!("0x{}", "00".repeat(32)),
            "extra_hash": format!("0x{}", "00".repeat(32)),
            "dao": "0x0000000000000000000000000000000000000000000000000000000000000000",
            "transactions_root": format!("0x{}", "00".repeat(32)),
            "witnesses_root": format!("0x{}", "00".repeat(32)),
            "uncles_root": format!("0x{}", "00".repeat(32)),
            "proposals_hash": format!("0x{}", "00".repeat(32)),
            "nonce": "0x0", "uncles_count": "0x0", "proposals_count": "0x0"
        },
        "uncles": [],
        "proposals": [],
        "transactions": [
            {
                "hash": format!("0x{}", "55".repeat(32)), "version": "0x0", "cell_deps": [], "header_deps": [],
                "inputs": [{"previous_output": {"tx_hash": format!("0x{}", "00".repeat(32)), "index": "0xffffffff"}, "since": "0x0"}],
                "outputs": [
                    cell(Value::Null),
                    cell(json!({"code_hash": "0x00000000000000000000000000000000000000000000000000545950455f4944", "hash_type": "type", "args": "0x8536c9d5d908bd89fc70099e4284870708b6632356aad98734fcf43f6f71c304"})),
                    cell(json!({"code_hash": format!("0x{}", "22".repeat(32)), "hash_type": "type", "args": "0x"})),
                    cell(Value::Null),
                    cell(json!({"code_hash": format!("0x{}", "33".repeat(32)), "hash_type": "type", "args": "0x"})),
                ],
                "outputs_data": ["0x", "0x", "0x", "0x", "0x"],
                "witnesses": []
            },
            tx(vec![cell(Value::Null), cell(Value::Null)])
        ]
    })
}

async fn start_gate_stub() -> (String, tokio::task::JoinHandle<()>) {
    async fn handler(State(_): State<()>, Json(req): Json<Value>) -> Json<Value> {
        let result = match req["method"].as_str().unwrap_or("") {
            "get_blockchain_info" => json!({
                "chain": faucet::pudge::PUDGE_CHAIN_NAME, "alerts": [], "difficulty": "0x1", "epoch": "0x1",
                "is_initial_block_download": false, "median_time": "0x1"
            }),
            "get_block_hash" => json!(faucet::pudge::PUDGE_GENESIS_HASH),
            "get_block_by_number" => stub_genesis_block(),
            other => return Json(json!({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": format!("unexpected {other}")}})),
        };
        Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result}))
    }
    let app = Router::new().route("/", post(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), handle)
}

fn http_get(port: u16, path: &str) -> Option<String> {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .ok()?;
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes())
        .ok()?;
    let mut buf = String::new();
    stream.read_to_string(&mut buf).ok()?;
    Some(buf.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or(buf))
}

#[tokio::test]
async fn legacy_mock_db_refused_and_explicit_intake_only_serves_pudge_page() {
    let dir = std::env::temp_dir().join(format!("faucet-startup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ckb_key = write_key(&dir, "ckb.json", 0x51);
    let cwbtc_key = write_key(&dir, "cwbtc.json", 0x52);
    let (rpc, stub) = start_gate_stub().await;

    // 1. Legacy mock DB (mock_inputs rows, no sender_mode marker) is refused
    //    before the HTTP listener ever binds.
    let legacy_db = dir.join("legacy-mock.db");
    {
        let state = faucet::FaucetState::new(&legacy_db.to_string_lossy(), Default::default())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO mock_inputs (asset, tx_hash, output_index, amount_base, created_at) \
             VALUES ('ckb', zeroblob(32), 0, 500000, 0)",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        state.pool.close().await;
    }
    let out = tokio::task::spawn_blocking({
        let rpc = rpc.clone();
        let db = legacy_db.clone();
        let key = ckb_key.clone();
        move || {
            Command::new(bin())
                .env_clear()
                .args([
                    "--db", &db.to_string_lossy(),
                    "--pudge-secrets", &key.to_string_lossy(),
                    "--pudge-rpc", &rpc,
                    "--pudge-indexer", &rpc,
                    "--no-sender",
                ])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(!out.status.success(), "legacy mock DB must be refused in real mode");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("mock input inventory"),
        "unexpected: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Explicit real intake-only (--no-sender) starts against the gated
    //    stub and serves a Pudge-first page (no default mock wording).
    let port = free_port();
    let db = dir.join("real-intake.db");
    let mut child = Command::new(bin())
        .env_clear()
        .args([
            "--db", &db.to_string_lossy(),
            "--addr", &format!("127.0.0.1:{port}"),
            "--pudge-secrets", &ckb_key.to_string_lossy(),
            "--pudge-cwbtc-secrets", &cwbtc_key.to_string_lossy(),
            "--real-cwbtc",
            "--pudge-rpc", &rpc,
            "--pudge-indexer", &rpc,
            "--no-sender",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(Some(cfg)) = tokio::task::spawn_blocking(move || http_get(port, "/api/config")).await.ok() {
            if cfg.contains("pudge-real") {
                break;
            }
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("faucet exited early: {status}");
        }
        assert!(Instant::now() < deadline, "faucet did not become ready");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let cfg: Value = serde_json::from_str(&http_get(port, "/api/config").unwrap()).unwrap();
    assert_eq!(cfg["mode"], "pudge-real");
    assert_eq!(cfg["network"], "ckb_testnet");
    assert_eq!(cfg["assets"], json!(["ckb", "cwbtc"]));

    let index = http_get(port, "/").unwrap();
    assert!(index.contains("测试网实模式"), "index missing testnet pill");
    assert!(!index.contains("本地模拟"), "index still defaults to mock wording");

    let js = http_get(port, "/app.js").unwrap();
    assert!(js.contains("已广播（测试网交易池）"), "app.js must default to testnet status labels");
    assert!(!index.contains("mock-banner"), "index still uses the old mock banner class");

    let _ = child.kill();
    let _ = child.wait();
    stub.abort();
    std::fs::remove_dir_all(&dir).ok();
}

/// Gate stub that counts `get_block_by_number` calls and can refuse them,
/// letting tests prove warm restarts skip the genesis block download.
#[cfg(unix)]
async fn start_counting_gate_stub() -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    tokio::task::JoinHandle<()>,
) {
    use axum::response::IntoResponse;
    #[derive(Clone)]
    struct CountingState {
        fetches: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        fail: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    async fn handler(
        State(st): State<CountingState>,
        Json(req): Json<Value>,
    ) -> axum::response::Response {
        use std::sync::atomic::Ordering;
        let id = req["id"].clone();
        match req["method"].as_str().unwrap_or("") {
            "get_blockchain_info" => Json(json!({"jsonrpc":"2.0","id":id,"result":{
                "chain": faucet::pudge::PUDGE_CHAIN_NAME, "alerts": [], "difficulty": "0x1", "epoch": "0x1",
                "is_initial_block_download": false, "median_time": "0x1"
            }}))
            .into_response(),
            "get_block_hash" => Json(json!({"jsonrpc":"2.0","id":id,"result": faucet::pudge::PUDGE_GENESIS_HASH}))
                .into_response(),
            "get_block_by_number" => {
                if st.fail.load(Ordering::SeqCst) {
                    Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"genesis fetch forbidden"}}))
                        .into_response()
                } else {
                    st.fetches.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"jsonrpc":"2.0","id":id,"result": stub_genesis_block()})).into_response()
                }
            }
            other => Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":format!("unexpected {other}")}}))
                .into_response(),
        }
    }
    let st = CountingState {
        fetches: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        fail: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let app = Router::new().route("/", post(handler)).with_state(st.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), st.fetches, st.fail, handle)
}

#[cfg(unix)]
async fn wait_http_ready(child: &mut std::process::Child, port: u16, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(Some(body)) = tokio::task::spawn_blocking(move || http_get(port, "/api/config"))
            .await
            .ok()
        {
            if body.contains("pudge-real") {
                return;
            }
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("faucet exited early before listening: {status}");
        }
        assert!(Instant::now() < deadline, "faucet did not become ready within {timeout:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(unix)]
async fn sigterm_and_expect_clean_exit(child: &mut std::process::Child) {
    unsafe {
        assert_eq!(libc::kill(child.id() as i32, libc::SIGTERM), 0, "kill SIGTERM failed");
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(
                status.code(),
                Some(0),
                "graceful shutdown should exit with code 0 (not by signal): {status:?}"
            );
            return;
        }
        assert!(Instant::now() < deadline, "process did not exit cleanly within 10s of SIGTERM");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn warm_restart_uses_cell_dep_cache_and_sigterm_exits_zero() {
    use std::sync::atomic::Ordering;

    let dir = std::env::temp_dir().join(format!("faucet-warm-restart-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ckb_key = write_key(&dir, "ckb.json", 0x57);
    let (rpc, fetches, fail_genesis, stub) = start_counting_gate_stub().await;

    let db = dir.join("warm.db");
    let cache_file = std::path::PathBuf::from(format!("{}.pudge-cell-dep.json", db.display()));
    let port = free_port();

    let spawn_child = || {
        Command::new(bin())
            .env_clear()
            .args([
                "--db", &db.to_string_lossy(),
                "--addr", &format!("127.0.0.1:{port}"),
                "--pudge-secrets", &ckb_key.to_string_lossy(),
                "--pudge-rpc", &rpc,
                "--pudge-indexer", &rpc,
                "--no-sender",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };

    // 1. Cold start: downloads genesis once and writes the cell-dep cache.
    let mut c1 = spawn_child();
    wait_http_ready(&mut c1, port, Duration::from_secs(15)).await;
    assert_eq!(fetches.load(Ordering::SeqCst), 1, "cold start fetches genesis once");
    assert!(cache_file.exists(), "cell-dep cache file written on first start");

    // 2. SIGTERM drains and exits with code 0, releasing the port.
    sigterm_and_expect_clean_exit(&mut c1).await;

    // 3. Warm restart: genesis fetch is forbidden by stub, so success proves
    //    the on-disk cell-dep cache was used; still verifies live node gate.
    fail_genesis.store(true, Ordering::SeqCst);
    let mut c2 = spawn_child();
    wait_http_ready(&mut c2, port, Duration::from_secs(15)).await;
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        1,
        "warm restart must NOT re-download the genesis block"
    );

    // 4. Warm process also handles SIGTERM gracefully.
    sigterm_and_expect_clean_exit(&mut c2).await;

    // 5. Tampered/foreign genesis_hash in cache is never trusted: process
    //    falls back to fetching and resolving genesis from the gated node.
    {
        let text = std::fs::read_to_string(&cache_file).unwrap();
        let mut v: Value = serde_json::from_str(&text).unwrap();
        v["genesis_hash"] = json!("0x0000000000000000000000000000000000000000000000000000000000000000");
        std::fs::write(&cache_file, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    }
    fail_genesis.store(false, Ordering::SeqCst);
    fetches.store(0, Ordering::SeqCst);
    let mut c3 = spawn_child();
    wait_http_ready(&mut c3, port, Duration::from_secs(15)).await;
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        1,
        "mismatched cache genesis_hash must force a fresh verified genesis fetch"
    );
    sigterm_and_expect_clean_exit(&mut c3).await;

    // 6. Poison cell_dep payload while keeping valid genesis_hash and stale
    //    sha256: integrity check must reject it and heal cache from node.
    {
        let text = std::fs::read_to_string(&cache_file).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert!(v.get("sha256").and_then(|s| s.as_str()).map(|s| !s.is_empty()).unwrap_or(false), "cache includes sha256 integrity field");
        let mut poisoned = v.clone();
        poisoned["cell_dep"]["out_point"]["tx_hash"] = json!(format!("0x{}", "ab".repeat(32)));
        std::fs::write(&cache_file, serde_json::to_vec_pretty(&poisoned).unwrap()).unwrap();
    }
    fetches.store(0, Ordering::SeqCst);
    let mut c4 = spawn_child();
    wait_http_ready(&mut c4, port, Duration::from_secs(15)).await;
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        1,
        "tampered cell_dep with mismatched sha256 must be rejected and refetched"
    );
    let healed: Value = serde_json::from_str(&std::fs::read_to_string(&cache_file).unwrap()).unwrap();
    assert_ne!(
        healed["cell_dep"]["out_point"]["tx_hash"],
        json!(format!("0x{}", "ab".repeat(32))),
        "cache file must be healed back to node-resolved cell_dep"
    );
    sigterm_and_expect_clean_exit(&mut c4).await;

    stub.abort();
    std::fs::remove_dir_all(&dir).ok();
}
