//! Offline verification of the read-only dual-asset inventory snapshot and
//! the same-wallet manual replenishment drill (docs/architecture.md §5).
//!
//! Uses ONLY synthetic 0600 keys, isolated temporary SQLite files and a
//! scriptable loopback Pudge JSON-RPC stub. Exercises the REAL
//! `PudgeRealEngine` + `Sender` + `PudgeNode`:
//!   1. queued claims stay `queued` when the two hot wallets have no
//!      unoccupied cells left while batch 1 is still in flight (`broadcast`),
//!      even when the lagging indexer keeps serving the spent inputs as live;
//!   2. after an inbound replenishment to the SAME hot wallets, the sender
//!      funds batch 2 exclusively from the new unoccupied inputs — never
//!      reusing batch 1's in-flight inputs and never re-sending batch 1;
//!   3. cWBTC snapshots distinguish token shortage from CKB capacity/fee
//!      shortage and count allocatable inputs via the engine's own prefix
//!      selector.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use ckb_sdk::constants::SIGHASH_TYPE_HASH;
use ckb_sdk::traits::LiveCell;
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, ScriptHashType},
    packed::{CellOutput, OutPoint, Script},
    prelude::*,
};
use faucet::address::{LockScript, SIGHASH_CODE_HASH};
use faucet::inventory::{connect_read_only, snapshot_wallet, InventoryQuery};
use faucet::pudge::{PudgeConfig, PudgeNode, CKB_SHANNONS, PUDGE_GENESIS_HASH};
use faucet::pudge_cwbtc::{cwbtc_type_script, pudge_address_of_lock, PudgeRealEngine};
use faucet::routes::router;
use faucet::sender::{Sender, SenderConfig};
use faucet::{
    connect, FaucetState, QuotaConfig, ServiceMode, CWBTC_CLAIM_BASE, SENDER_MODE_PUDGE_REAL,
};
use secp256k1::SecretKey;
use serde_json::{json, Value};
use tower::ServiceExt;

const T0: i64 = 1_796_054_400;
const TOKEN_100: u128 = 10_000_000_000;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "faucet-inventory-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn key(seed: u8) -> SecretKey {
    SecretKey::from_slice(&[seed; 32]).unwrap()
}

fn lock_of(seed: u8) -> Script {
    let pk = secp256k1::PublicKey::from_secret_key(&ckb_sdk::SECP256K1, &key(seed));
    let h160 = ckb_hash::blake2b_256(&pk.serialize()[..])[..20].to_vec();
    Script::new_builder()
        .code_hash(SIGHASH_TYPE_HASH.pack())
        .hash_type(ScriptHashType::Type)
        .args(Bytes::from(h160).pack())
        .build()
}

fn write_key_file(dir: &Path, name: &str, sk: &SecretKey) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        serde_json::to_string(&faucet::pudge::PudgeSecretsFile {
            private_key: format!("0x{}", hex(&sk.secret_bytes())),
            address: pudge_address_of_lock(&lock_of_bytes(sk)),
        })
        .unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    path
}

fn lock_of_bytes(sk: &SecretKey) -> Script {
    let pk = secp256k1::PublicKey::from_secret_key(&ckb_sdk::SECP256K1, sk);
    let h160 = ckb_hash::blake2b_256(&pk.serialize()[..])[..20].to_vec();
    Script::new_builder()
        .code_hash(SIGHASH_TYPE_HASH.pack())
        .hash_type(ScriptHashType::Type)
        .args(Bytes::from(h160).pack())
        .build()
}

fn live_cell(
    tag: u8,
    index: u32,
    lock: &Script,
    token: Option<u128>,
    capacity_ckb: u64,
) -> LiveCell {
    LiveCell {
        output: CellOutput::new_builder()
            .lock(lock.clone())
            .type_(token.map(|_| cwbtc_type_script()).pack())
            .capacity(Capacity::shannons(capacity_ckb * CKB_SHANNONS).pack())
            .build(),
        output_data: token
            .map(|v| Bytes::from(v.to_le_bytes().to_vec()))
            .unwrap_or_default(),
        out_point: OutPoint::new_builder()
            .tx_hash([tag; 32].pack())
            .index(index)
            .build(),
        block_number: 100,
        tx_index: 0,
    }
}

fn outpoint_id(c: &LiveCell) -> String {
    let idx: u32 = c.out_point.index().unpack();
    format!("{}:{idx}", hex(c.out_point.tx_hash().as_slice()))
}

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
            "extra_hash": format!("0x{}", "00".repeat(32)), "dao": "0x0000000000000000000000000000000000000000000000000000000000000000",
            "transactions_root": format!("0x{}", "00".repeat(32)), "witnesses_root": format!("0x{}", "00".repeat(32)),
            "uncles_root": format!("0x{}", "00".repeat(32)), "proposals_hash": format!("0x{}", "00".repeat(32)),
            "nonce": "0x0", "uncles_count": "0x0", "proposals_count": "0x0"
        },
        "uncles": [], "proposals": [],
        "transactions": [
            {
                "hash": format!("0x{}", "55".repeat(32)), "version": "0x0", "cell_deps": [], "header_deps": [],
                "inputs": [{"previous_output": {"tx_hash": format!("0x{}", "00".repeat(32)), "index": "0xffffffff"}, "since": "0x0"}],
                "outputs": [
                    cell(Value::Null),
                    cell(json!({"code_hash": "0x00000000000000000000000000000000000000000000000000545950455f4944", "hash_type": "type", "args": "0x8536c9d5d908bd89fc70099e4284870708b6632356aad98734fcf43f6f71c304"})),
                    cell(json!({"code_hash": format!("0x{}", "22".repeat(32)), "hash_type": "type", "args": "0x"})),
                    cell(Value::Null), cell(json!({"code_hash": format!("0x{}", "33".repeat(32)), "hash_type": "type", "args": "0x"})),
                ],
                "outputs_data": ["0x", "0x", "0x", "0x", "0x"], "witnesses": []
            },
            tx(vec![cell(Value::Null), cell(Value::Null)])
        ]
    })
}

struct DrillStub {
    cells: Mutex<Vec<LiveCell>>,
    auto_confirm: AtomicBool,
    indexer_lag: AtomicBool,
    lag_snapshot: Mutex<Option<Vec<LiveCell>>>,
    spent: Mutex<HashSet<String>>,
    sent: Mutex<Vec<Value>>,
}

impl DrillStub {
    fn replenish(&self, new_cells: Vec<LiveCell>) {
        let mut cells = self.cells.lock().unwrap();
        for c in &new_cells {
            assert!(
                !self.spent.lock().unwrap().contains(&outpoint_id(c)),
                "replenishment must use fresh outpoints"
            );
        }
        cells.extend(new_cells);
    }

    fn set_lag(&self, lag: bool) {
        let mut snap = self.lag_snapshot.lock().unwrap();
        if lag && !self.indexer_lag.swap(true, Ordering::SeqCst) {
            *snap = Some(self.cells.lock().unwrap().clone());
        } else if !lag && self.indexer_lag.swap(false, Ordering::SeqCst) {
            *snap = None;
        }
    }
}

async fn start_stub(stub: Arc<DrillStub>) -> (String, tokio::task::JoinHandle<()>) {
    async fn handler(
        State(stub): State<Arc<DrillStub>>,
        Json(req): Json<Value>,
    ) -> axum::response::Response {
        let method = req["method"].as_str().unwrap_or("");
        let params = req["params"].as_array().cloned().unwrap_or_default();
        let result = match method {
            "get_blockchain_info" => json!({
                "chain": "ckb_testnet", "alerts": [], "difficulty": "0x1", "epoch": "0x1",
                "is_initial_block_download": false, "median_time": "0x1"
            }),
            "get_block_hash" => json!(PUDGE_GENESIS_HASH),
            "get_block_by_number" => stub_genesis_block(),
            "get_indexer_tip" => {
                json!({"block_hash": format!("0x{}", "11".repeat(32)), "block_number": "0x1000"})
            }
            "get_cells" => {
                let script: Script = serde_json::from_value::<ckb_jsonrpc_types::Script>(
                    params[0]["script"].clone(),
                )
                .unwrap()
                .into();
                let spent = stub.spent.lock().unwrap();
                let snap = stub.lag_snapshot.lock().unwrap();
                let source: &[LiveCell] = if stub.indexer_lag.load(Ordering::SeqCst) {
                    snap.as_deref().unwrap_or(&[])
                } else {
                    &stub.cells.lock().unwrap()
                };
                let objects: Vec<Value> = source.iter().filter(|c| {
                    c.output.lock() == script
                        && (stub.indexer_lag.load(Ordering::SeqCst) || !spent.contains(&outpoint_id(c)))
                }).map(|c| {
                    let cap: u64 = c.output.capacity().unpack();
                    let idx: u32 = c.out_point.index().unpack();
                    json!({
                        "block_number": "0x10",
                        "out_point": {"index": format!("0x{idx:x}"), "tx_hash": format!("0x{}", hex(c.out_point.tx_hash().as_slice()))},
                        "output": {
                            "capacity": format!("0x{cap:x}"),
                            "lock": serde_json::to_value(ckb_jsonrpc_types::Script::from(c.output.lock())).unwrap(),
                            "type": c.output.type_().to_opt().map(|s| serde_json::to_value(ckb_jsonrpc_types::Script::from(s)).unwrap()).unwrap_or(Value::Null),
                        },
                        "output_data": format!("0x{}", hex(c.output_data.as_ref())),
                        "tx_index": "0x0"
                    })
                }).collect();
                json!({"last_cursor": "0x", "objects": objects})
            }
            "get_live_cell" => {
                let hash = params[0]["tx_hash"]
                    .as_str()
                    .unwrap()
                    .trim_start_matches("0x");
                let idx = u32::from_str_radix(
                    params[0]["index"]
                        .as_str()
                        .unwrap()
                        .trim_start_matches("0x"),
                    16,
                )
                .unwrap();
                let spent = stub.spent.lock().unwrap();
                let snap = stub.lag_snapshot.lock().unwrap();
                let lagging = stub.indexer_lag.load(Ordering::SeqCst);
                let source: &[LiveCell] = if lagging {
                    snap.as_deref().unwrap_or(&[])
                } else {
                    &stub.cells.lock().unwrap()
                };
                let found = source.iter().find(|c| {
                    hex(c.out_point.tx_hash().as_slice()) == hash
                        && u32::from(c.out_point.index()) == idx
                        && (lagging || !spent.contains(&outpoint_id(c)))
                });
                match found {
                    Some(c) => json!({
                        "status": "live", "block_hash": format!("0x{}", "22".repeat(32)),
                        "cell": {
                            "output": {
                                "capacity": format!("0x{:x}", { let v: u64 = c.output.capacity().unpack(); v }),
                                "lock": serde_json::to_value(ckb_jsonrpc_types::Script::from(c.output.lock())).unwrap(),
                                "type": c.output.type_().to_opt().map(|s| serde_json::to_value(ckb_jsonrpc_types::Script::from(s)).unwrap()).unwrap_or(Value::Null),
                            },
                            "data": {"content": format!("0x{}", hex(c.output_data.as_ref())), "hash": format!("0x{}", "33".repeat(32))}
                        }
                    }),
                    None => json!({"status": "dead", "cell": null}),
                }
            }
            "estimate_cycles" => json!({"cycles": "0x19639f"}),
            "send_transaction" => {
                let json_tx: ckb_jsonrpc_types::Transaction =
                    serde_json::from_value(params[0].clone()).unwrap();
                let view = ckb_types::packed::Transaction::from(json_tx).into_view();
                let hash = format!("0x{}", hex(view.hash().as_slice()));
                let mut spent = stub.spent.lock().unwrap();
                for input in view.inputs() {
                    spent.insert(outpoint_id(&LiveCell {
                        out_point: input.previous_output(),
                        output: CellOutput::default(),
                        output_data: Bytes::new(),
                        block_number: 0,
                        tx_index: 0,
                    }));
                }
                drop(spent);
                stub.sent
                    .lock()
                    .unwrap()
                    .push(json!({"tx_hash": hash, "inputs": view.inputs().len()}));
                json!(hash)
            }
            "get_transaction" => {
                let requested = params[0].as_str().unwrap_or("").trim_start_matches("0x");
                let sent = stub.sent.lock().unwrap();
                if sent
                    .iter()
                    .any(|s| s["tx_hash"].as_str().unwrap().trim_start_matches("0x") == requested)
                {
                    serde_json::to_value(ckb_jsonrpc_types::TransactionWithStatusResponse {
                        transaction: None,
                        cycles: None,
                        time_added_to_pool: Some(0x100u64.into()),
                        tx_status: if stub.auto_confirm.load(Ordering::SeqCst) {
                            ckb_jsonrpc_types::TxStatus::committed(
                                0x100u64.into(),
                                ckb_types::H256::from([0x22u8; 32]),
                                0u32.into(),
                            )
                        } else {
                            ckb_jsonrpc_types::TxStatus::pending()
                        },
                        fee: None,
                        min_replace_fee: None,
                    })
                    .unwrap()
                } else {
                    Value::Null
                }
            }
            other => json!({"error": format!("unexpected {other}")}),
        };
        Json(json!({"jsonrpc": "2.0", "id": req["id"].clone(), "result": result})).into_response()
    }
    let app = Router::new().route("/", post(handler)).with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, handle)
}

async fn post_claim(app: &Router, ip: IpAddr, asset: &str, tag: u8, req_id: &str) -> i64 {
    let amount = if asset == "cwbtc" { 100 } else { 10_000 };
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/claims")
                .header("content-type", "application/json")
                .extension(ConnectInfo(SocketAddr::new(ip, 0)))
                .body(Body::from(
                    json!({
                        "asset": asset, "address": LockScript::short_address(&[tag; 20]),
                        "amount": amount, "request_id": req_id
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    body["id"].as_i64().unwrap()
}

async fn batch_inputs(state: &FaucetState, batch_id: i64) -> HashSet<String> {
    let rows: Vec<(Vec<u8>, i64)> =
        sqlx::query_as("SELECT tx_hash, output_index FROM input_occupancies WHERE batch_id = ?")
            .bind(batch_id)
            .fetch_all(&state.pool)
            .await
            .unwrap();
    rows.into_iter()
        .map(|(h, i)| format!("{}:{i}", hex(&h)))
        .collect()
}

async fn read_snapshot(
    db: &str,
    url: &str,
    asset: faucet::Asset,
    lock: &Script,
) -> faucet::inventory::InventoryReport {
    let pool = connect_read_only(db).await.unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let report = snapshot_wallet(
        &pool,
        InventoryQuery {
            rpc: url.to_string(),
            indexer: url.to_string(),
            asset,
            lock: lock.clone(),
            wallet_address: pudge_address_of_lock(lock),
            min_confirmations: 4,
            max_fee_shannons: CKB_SHANNONS / 100,
            max_recipients: 100,
            read_at_unix: now,
        },
    )
    .await
    .unwrap();
    pool.close().await;
    report
}

#[tokio::test]
async fn read_only_snapshot_and_same_wallet_replenishment_drill() {
    let dir = temp_dir("drill");
    let ckb_key_path = write_key_file(&dir, "ckb.json", &key(0x41));
    let cwbtc_key_path = write_key_file(&dir, "cwbtc.json", &key(0x42));
    let ckb_lock = lock_of(0x41);
    let cwbtc_lock = lock_of(0x42);

    // Initial inventory: exactly one batch per asset, zero headroom for claim 2.
    let initial_cells = vec![
        live_cell(0xaa, 0, &ckb_lock, None, 15_000),
        live_cell(0xbb, 0, &cwbtc_lock, Some(TOKEN_100), 200),
        live_cell(0xcc, 0, &cwbtc_lock, None, 10_000),
    ];
    let stub = Arc::new(DrillStub {
        cells: Mutex::new(initial_cells.clone()),
        auto_confirm: AtomicBool::new(false), // batches stay pending in mempool
        indexer_lag: AtomicBool::new(false),
        lag_snapshot: Mutex::new(None),
        spent: Mutex::new(HashSet::new()),
        sent: Mutex::new(Vec::new()),
    });
    let (url, server) = start_stub(stub.clone()).await;

    // 1. connect_read_only never creates or migrates a missing DB.
    let missing = dir.join("missing.db");
    assert!(connect_read_only(missing.to_str().unwrap()).await.is_err());
    assert!(!missing.exists());

    let db = dir.join("drill.db");
    let db_str = db.to_str().unwrap();
    let clock = Arc::new(AtomicI64::new(T0));
    let state = Arc::new(FaucetState {
        pool: connect(db_str).await.unwrap(),
        now: {
            let c = clock.clone();
            Arc::new(move || c.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: true,
    });
    faucet::claim_sender_mode(&state.pool, SENDER_MODE_PUDGE_REAL)
        .await
        .unwrap();
    let app = router(state.clone());
    let meta_before: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM meta")
        .fetch_all(&state.pool)
        .await
        .unwrap();

    // Read-only snapshot before intake: no claims queued, one available cell per wallet.
    let s0_ckb = read_snapshot(db_str, &url, faucet::Asset::Ckb, &ckb_lock).await;
    let s0_cw = read_snapshot(db_str, &url, faucet::Asset::Cwbtc, &cwbtc_lock).await;
    assert_eq!(s0_ckb.available_cells.len(), 1);
    assert_eq!(s0_ckb.available_capacity_shannons, 15_000 * CKB_SHANNONS);
    assert_eq!(s0_cw.available_cells.len(), 2);
    assert_eq!(s0_cw.available_token_base, TOKEN_100);
    assert_eq!(s0_cw.available_capacity_shannons, 10_200 * CKB_SHANNONS);
    assert!(s0_cw.stop_reasons.contains(&"no_queued_claims".to_string()));

    // 2. Two CKB + two cWBTC claims; batch 1 drains both wallets into
    //    in-flight `broadcast` batches while claim 2 of each asset stays queued.
    let ckb1 = post_claim(
        &app,
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11)),
        "ckb",
        0x51,
        "ckb-1",
    )
    .await;
    let ckb2 = post_claim(
        &app,
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 12)),
        "ckb",
        0x52,
        "ckb-2",
    )
    .await;
    let cw1 = post_claim(
        &app,
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 13)),
        "cwbtc",
        0x53,
        "cw-1",
    )
    .await;
    let cw2 = post_claim(
        &app,
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 14)),
        "cwbtc",
        0x54,
        "cw-2",
    )
    .await;

    let url_for_engine = url.clone();
    let engine = Arc::new(
        tokio::task::spawn_blocking(move || {
            let ckb_cfg = PudgeConfig {
                rpc: url_for_engine.clone(),
                indexer: url_for_engine,
                secrets_path: ckb_key_path,
                ..Default::default()
            };
            let cw_cfg = PudgeConfig {
                secrets_path: cwbtc_key_path,
                ..ckb_cfg.clone()
            };
            PudgeRealEngine::connect(&ckb_cfg, Some(&cw_cfg))
        })
        .await
        .unwrap()
        .unwrap(),
    );
    let sender = Sender::new(
        state.clone(),
        Arc::new(PudgeNode::from_rpc(url.clone()).unwrap()),
        engine,
        SenderConfig {
            max_recipients: 100,
            poll_interval: Duration::from_millis(50),
            confirm_after: Duration::ZERO,
            replay_base: Duration::from_secs(30),
            replay_max: Duration::from_secs(300),
        },
    );

    let r1 = sender.tick().await.unwrap();
    assert_eq!((r1.batches_created, r1.batches_broadcast), (2, 2));
    assert_eq!(stub.sent.lock().unwrap().len(), 2);

    // Turn on indexer lag AFTER batch 1 is in flight: the stub keeps serving
    // batch 1's spent cells as live, yet SQLite occupancy must exclude them.
    stub.set_lag(true);
    let r2 = sender.tick().await.unwrap();
    assert_eq!(
        (r2.batches_created, r2.replays),
        (0, 0),
        "insufficient unoccupied inventory keeps claims queued"
    );
    assert_eq!(stub.sent.lock().unwrap().len(), 2, "no duplicate broadcast");

    // Catch the indexer up so batch 1's spent cells disappear from get_cells:
    // SQLite occupancy still excludes them, and tx_hex recovers token totals.
    stub.set_lag(false);
    let s1_ckb = read_snapshot(db_str, &url, faucet::Asset::Ckb, &ckb_lock).await;
    let s1_cw = read_snapshot(db_str, &url, faucet::Asset::Cwbtc, &cwbtc_lock).await;
    assert!(s1_ckb.available_cells.is_empty());
    assert_eq!(s1_ckb.in_flight_cells, 1);
    assert_eq!(
        s1_ckb.in_flight_capacity_unknown_cells, 1,
        "caught-up index hides spent CKB capacity"
    );
    assert_eq!(
        s1_ckb.in_flight_output_capacity_shannons, 1_499_999_998_540,
        "recipient 10,000 CKB + same-wallet change = inputs - fee"
    );
    assert_eq!(s1_ckb.in_flight_batches[0].node_status, "accepted");
    assert_eq!(s1_ckb.queued_claims, 1);
    assert_eq!(s1_ckb.max_fundable_queued_claims, 0);
    assert!(s1_ckb
        .stop_reasons
        .contains(&"all_wallet_inputs_occupied_by_in_flight_batches".to_string()));

    assert!(s1_cw.available_cells.is_empty());
    assert_eq!(s1_cw.in_flight_cells, 2);
    assert_eq!(s1_cw.in_flight_capacity_unknown_cells, 2);
    assert_eq!(s1_cw.in_flight_token_base, TOKEN_100, "exact token recovered from persisted signed tx_hex even when caught-up index hides spent inputs");
    assert_eq!(s1_cw.max_fundable_queued_claims, 0);
    assert!(s1_cw
        .stop_reasons
        .contains(&"all_wallet_inputs_occupied_by_in_flight_batches".to_string()));

    // 3. Replenish the SAME hot wallets with fresh inbound cells, then let the
    //    indexer catch up so the new cells are visible.
    let replenish_ckb = live_cell(0xdd, 0, &ckb_lock, None, 20_000);
    let replenish_cw_token = live_cell(0xde, 0, &cwbtc_lock, Some(TOKEN_100), 200);
    let replenish_cw_plain = live_cell(0xdf, 0, &cwbtc_lock, None, 2_000);
    stub.replenish(vec![
        replenish_ckb.clone(),
        replenish_cw_token.clone(),
        replenish_cw_plain.clone(),
    ]);
    stub.set_lag(false);

    let s2_ckb = read_snapshot(db_str, &url, faucet::Asset::Ckb, &ckb_lock).await;
    let s2_cw = read_snapshot(db_str, &url, faucet::Asset::Cwbtc, &cwbtc_lock).await;
    assert_eq!(s2_ckb.available_cells.len(), 1);
    assert_eq!(
        s2_ckb.available_cells[0].outpoint,
        format!("0x{}", outpoint_id(&replenish_ckb))
    );
    assert_eq!(s2_ckb.max_fundable_queued_claims, 1);
    assert_eq!(s2_cw.available_cells.len(), 2);
    assert_eq!(s2_cw.available_token_base, TOKEN_100);
    assert_eq!(s2_cw.available_capacity_shannons, 2_200 * CKB_SHANNONS);
    assert_eq!(s2_cw.max_fundable_queued_claims, 1);
    // Batch 1 inputs are still in-flight and untouched by the replenishment.
    assert_eq!(s2_ckb.in_flight_cells, 1);
    assert_eq!(s2_cw.in_flight_cells, 2);

    // 4. Sender resumes disbursement using ONLY the replenished cells.
    let r3 = sender.tick().await.unwrap();
    assert_eq!((r3.batches_created, r3.batches_broadcast), (2, 2));
    assert_eq!(stub.sent.lock().unwrap().len(), 4);
    let batch1_ckb_inputs = batch_inputs(&state, 1).await;
    let batch1_cw_inputs = batch_inputs(&state, 2).await;
    let batch2_ckb_inputs = batch_inputs(&state, 3).await;
    let batch2_cw_inputs = batch_inputs(&state, 4).await;
    assert_eq!(
        batch1_ckb_inputs,
        HashSet::from([outpoint_id(&initial_cells[0])])
    );
    assert_eq!(
        batch2_ckb_inputs,
        HashSet::from([outpoint_id(&replenish_ckb)])
    );
    assert!(batch1_ckb_inputs.is_disjoint(&batch2_ckb_inputs));
    assert_eq!(
        batch2_cw_inputs,
        HashSet::from([
            outpoint_id(&replenish_cw_token),
            outpoint_id(&replenish_cw_plain)
        ])
    );
    assert!(batch1_cw_inputs.is_disjoint(&batch2_cw_inputs));

    // 5. Confirm all 4 batches: claims converge without any resend or new batch.
    stub.auto_confirm.store(true, Ordering::SeqCst);
    let r4 = sender.tick().await.unwrap();
    assert_eq!((r4.batches_confirmed, r4.batches_created), (4, 0));
    assert_eq!(stub.sent.lock().unwrap().len(), 4);
    for (id, batch) in [(ckb1, 1), (ckb2, 3), (cw1, 2), (cw2, 4)] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/claims/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["status"], "confirmed");
        assert_eq!(body["batch_id"], batch);
    }
    let hashes: Vec<String> = sqlx::query_scalar("SELECT tx_hash FROM batches ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert_eq!(
        hashes.iter().collect::<HashSet<_>>().len(),
        4,
        "each batch has a distinct tx hash"
    );

    let s3_ckb = read_snapshot(db_str, &url, faucet::Asset::Ckb, &ckb_lock).await;
    let s3_cw = read_snapshot(db_str, &url, faucet::Asset::Cwbtc, &cwbtc_lock).await;
    assert_eq!(s3_ckb.queued_claims, 0);
    assert_eq!(s3_cw.queued_claims, 0);
    assert_eq!(s3_ckb.in_flight_cells, 0);
    assert_eq!(s3_cw.in_flight_cells, 0);
    assert_eq!(
        s3_cw.available_token_base, 0,
        "exact-cover token inputs leave no token balance"
    );

    // The read-only snapshot never wrote to the database.
    let meta_after: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM meta")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert_eq!(meta_before, meta_after);
    assert_eq!(
        faucet::sender_mode(&state.pool).await.unwrap().as_deref(),
        Some(SENDER_MODE_PUDGE_REAL)
    );

    state.pool.close().await;
    server.abort();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn cwbtc_snapshot_separates_token_and_capacity_shortages() {
    let dir = temp_dir("shortage");
    let cwbtc_lock = lock_of(0x42);
    let stub = Arc::new(DrillStub {
        cells: Mutex::new(vec![
            live_cell(0xbb, 0, &cwbtc_lock, Some(5_000_000_000), 200), // only 50 cWBTC
            live_cell(0xcc, 0, &cwbtc_lock, None, 10_000),
        ]),
        auto_confirm: AtomicBool::new(true),
        indexer_lag: AtomicBool::new(false),
        lag_snapshot: Mutex::new(None),
        spent: Mutex::new(HashSet::new()),
        sent: Mutex::new(Vec::new()),
    });
    let (url, server) = start_stub(stub.clone()).await;
    let db = dir.join("shortage.db");
    let state = FaucetState::new(db.to_str().unwrap(), QuotaConfig::default())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO claims (asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, amount_base, source_ip, status, created_at) \
         VALUES ('cwbtc', 'cw-short', ?, ?, 1, ?, ?, '192.0.2.1', 'queued', ?)",
    )
    .bind(LockScript::short_address(&[0x61; 20]))
    .bind(SIGHASH_CODE_HASH.as_slice())
    .bind([0x61; 20].as_slice())
    .bind(CWBTC_CLAIM_BASE)
    .bind(T0)
    .execute(&state.pool).await.unwrap();

    let s = read_snapshot(
        db.to_str().unwrap(),
        &url,
        faucet::Asset::Cwbtc,
        &cwbtc_lock,
    )
    .await;
    assert_eq!(s.max_fundable_queued_claims, 0);
    assert!(s
        .stop_reasons
        .contains(&"insufficient_cwbtc_token_balance_replenish_token".to_string()));
    assert!(!s
        .stop_reasons
        .iter()
        .any(|r| r.starts_with("insufficient_ckb_capacity")));

    // Enough token, zero plain CKB and only a 200-CKB token cell: capacity shortage.
    stub.replenish(vec![live_cell(0xbb, 1, &cwbtc_lock, Some(TOKEN_100), 200)]);
    stub.spent
        .lock()
        .unwrap()
        .insert(outpoint_id(&live_cell(0xcc, 0, &cwbtc_lock, None, 10_000)));
    let s2 = read_snapshot(
        db.to_str().unwrap(),
        &url,
        faucet::Asset::Cwbtc,
        &cwbtc_lock,
    )
    .await;
    assert_eq!(s2.available_token_base, 15_000_000_000);
    assert_eq!(s2.available_plain_ckb_cells, 0);
    assert_eq!(s2.max_fundable_queued_claims, 0);
    assert!(s2.stop_reasons.contains(
        &"insufficient_ckb_capacity_for_recipients_token_change_plain_change_and_fee".to_string()
    ));

    // Add a plain CKB cell: now one claim is fundable.
    stub.replenish(vec![live_cell(0xcc, 1, &cwbtc_lock, None, 2_000)]);
    let s3 = read_snapshot(
        db.to_str().unwrap(),
        &url,
        faucet::Asset::Cwbtc,
        &cwbtc_lock,
    )
    .await;
    assert_eq!(s3.max_fundable_queued_claims, 1);

    // A second queued claim with 200 cWBTC available is capped by max_recipients=1,
    // matching Sender::oldest_queued's LIMIT clause.
    sqlx::query(
        "INSERT INTO claims (asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, amount_base, source_ip, status, created_at) \
         VALUES ('cwbtc', 'cw-short-2', ?, ?, 1, ?, ?, '192.0.2.2', 'queued', ?)",
    )
    .bind(LockScript::short_address(&[0x62; 20]))
    .bind(SIGHASH_CODE_HASH.as_slice())
    .bind([0x62; 20].as_slice())
    .bind(CWBTC_CLAIM_BASE)
    .bind(T0)
    .execute(&state.pool).await.unwrap();
    let ro = connect_read_only(db.to_str().unwrap()).await.unwrap();
    let capped = snapshot_wallet(
        &ro,
        InventoryQuery {
            rpc: url.clone(),
            indexer: url.clone(),
            asset: faucet::Asset::Cwbtc,
            lock: cwbtc_lock.clone(),
            wallet_address: pudge_address_of_lock(&cwbtc_lock),
            min_confirmations: 4,
            max_fee_shannons: CKB_SHANNONS / 100,
            max_recipients: 1,
            read_at_unix: T0,
        },
    )
    .await
    .unwrap();
    assert_eq!(capped.queued_claims, 2);
    assert_eq!(capped.batch_candidate_claims, 1);
    assert_eq!(capped.max_fundable_queued_claims, 1);
    ro.close().await;

    state.pool.close().await;
    server.abort();
    std::fs::remove_dir_all(&dir).ok();
}
