//! Offline verification of the real Pudge cWBTC sender module
//! (`faucet/src/pudge_cwbtc.rs`). Exercises the actual ckb-sdk 5.1.0
//! `SudtTransactionBuilder` + `TransactionSigner` path with no external
//! network:
//!   * token change and multi-token-input merging / exact cover;
//!   * insufficient CKB capacity and insufficient token balance -> stay queued;
//!   * occupied outpoints skipped (token + plain CKB cells) against SQLite;
//!   * CKB / cWBTC hot-wallet isolation and recipient / fee / tamper checks;
//!   * dual-asset real intake + `/api/config` + existing real CKB data query.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{Request, StatusCode};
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
use faucet::engine::TxEngine;
use faucet::pudge::{PudgeConfig, PudgeError, CKB_SHANNONS};
use faucet::pudge_cwbtc::{
    build_signed_cwbtc_tx, cwbtc_cell_dep, cwbtc_recipient_outputs, cwbtc_type_script,
    pudge_address_of_lock, select_cwbtc_prefix, token_amount, validate_cwbtc_tx,
    verify_hot_wallet_signature, PudgeRealEngine, RECIPIENT_CAPACITY_SHANNONS,
};
use faucet::routes::router;
use faucet::{
    connect, ClaimRow, FaucetState, QuotaConfig, ServiceMode, SENDER_MODE_MOCK,
    SENDER_MODE_PUDGE_REAL, CWBTC_CLAIM_BASE,
};
use secp256k1::SecretKey;
use serde_json::{json, Value};
use tower::ServiceExt;

const T0: i64 = 1_796_054_400;
const TOKEN_100: u128 = 10_000_000_000; // 100 * 10^8

fn temp_db(name: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "faucet-cwbtc-{name}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    path.to_string_lossy().into_owned()
}

fn key(seed: u8) -> SecretKey {
    SecretKey::from_slice(&[seed; 32]).unwrap()
}

fn lock_from_args(args: [u8; 20]) -> Script {
    Script::new_builder()
        .code_hash(SIGHASH_TYPE_HASH.pack())
        .hash_type(ScriptHashType::Type)
        .args(Bytes::from(args.to_vec()).pack())
        .build()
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

fn fake_outpoint(tag: u8) -> OutPoint {
    OutPoint::new_builder()
        .tx_hash([tag; 32].pack())
        .index(0u32)
        .build()
}

fn live_cell(
    tag: u8,
    lock: &Script,
    type_script: Option<Script>,
    capacity_ckb: u64,
    token_raw: Option<u128>,
) -> LiveCell {
    let output = CellOutput::new_builder()
        .lock(lock.clone())
        .type_(type_script.pack())
        .capacity(Capacity::shannons(capacity_ckb * CKB_SHANNONS).pack())
        .build();
    LiveCell {
        output,
        output_data: token_raw
            .map(|v| Bytes::from(v.to_le_bytes().to_vec()))
            .unwrap_or_default(),
        out_point: fake_outpoint(tag),
        block_number: 100,
        tx_index: 0,
    }
}

fn cwbtc_claim(id: i64, recipient_args: [u8; 20]) -> ClaimRow {
    ClaimRow {
        id,
        asset: "cwbtc".to_string(),
        request_id: format!("cwbtc-req-{id}"),
        address: LockScript::short_address(&recipient_args),
        lock_code_hash: SIGHASH_CODE_HASH.to_vec(),
        lock_hash_type: 1,
        lock_args: recipient_args.to_vec(),
        amount_base: CWBTC_CLAIM_BASE,
        source_ip: "192.0.2.10".to_string(),
        status: "queued".to_string(),
        created_at: T0,
        batch_id: None,
    }
}

fn cell_map(cells: &[&LiveCell]) -> std::collections::BTreeMap<String, LiveCell> {
    cells
        .iter()
        .map(|c| {
            let idx: u32 = c.out_point.index().unpack();
            let hash = hex::encode(c.out_point.tx_hash().as_slice());
            (format!("{hash}:{idx}"), (*c).clone())
        })
        .collect()
}

mod hex {
    pub fn encode(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn outputs_by_lock(tx: &ckb_types::core::TransactionView, lock: &Script) -> Vec<(CellOutput, Vec<u8>)> {
    tx.outputs()
        .into_iter()
        .zip(tx.outputs_data())
        .filter(|(o, _)| o.lock() == *lock)
        .map(|(o, d)| (o, d.raw_data().to_vec()))
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Token change (single input)
// ---------------------------------------------------------------------------

#[test]
fn token_change_single_input() {
    let sender = lock_of(0x11);
    let recipient = lock_from_args([0x22; 20]);
    let token = live_cell(1, &sender, Some(cwbtc_type_script()), 200, Some(15_000_000_000));
    let plain = live_cell(2, &sender, None, 10_000, None);
    let claims = vec![cwbtc_claim(1, [0x22; 20])];

    let built = build_signed_cwbtc_tx(
        &sender,
        &key(0x11),
        None,
        vec![token.clone()],
        vec![plain.clone()],
        &claims,
        CKB_SHANNONS / 100,
    )
    .unwrap()
    .expect("funded");

    let tx = ckb_types::packed::Transaction::from_slice(&built.tx_hex).unwrap().into_view();
    assert!(verify_hot_wallet_signature(&tx, &sender).unwrap());
    let map = cell_map(&[&token, &plain]);
    let fee = validate_cwbtc_tx(&tx, &sender, &claims, &map, CKB_SHANNONS / 100).unwrap();
    assert!(fee >= built.tx_hex.len() as u64 + 1_000, "fee covers signed size + margin: {fee}");

    // Recipient output: 100 cWBTC, 200 CKB.
    let recip_outs = outputs_by_lock(&tx, &recipient);
    assert_eq!(recip_outs.len(), 1);
    let recip_cap: u64 = recip_outs[0].0.capacity().unpack();
    assert_eq!(recip_cap, RECIPIENT_CAPACITY_SHANNONS);
    assert_eq!(recip_outs[0].1, TOKEN_100.to_le_bytes().to_vec());

    // Token change: 50 cWBTC to sender lock with cWBTC type script.
    let sender_typed: Vec<_> = outputs_by_lock(&tx, &sender)
        .into_iter()
        .filter(|(o, _)| o.type_().to_opt().as_ref() == Some(&cwbtc_type_script()))
        .collect();
    assert_eq!(sender_typed.len(), 1);
    let change: u64 = sender_typed[0].0.capacity().unpack();
    assert_eq!(change, 146 * CKB_SHANNONS);
    assert_eq!(token_amount(&sender_typed[0].1).unwrap(), 5_000_000_000);

    // Plain CKB change: no type, empty data, >= 61 CKB occupied capacity.
    let plain_change: Vec<_> = outputs_by_lock(&tx, &sender)
        .into_iter()
        .filter(|(o, _)| o.type_().is_none())
        .collect();
    assert_eq!(plain_change.len(), 1);
    let change_cap: u64 = plain_change[0].0.capacity().unpack();
    assert!(change_cap >= 61 * CKB_SHANNONS);
    assert_eq!(200 * CKB_SHANNONS + 10_000 * CKB_SHANNONS - 200 * CKB_SHANNONS - 146 * CKB_SHANNONS - change_cap - fee, 0);
}

// ---------------------------------------------------------------------------
// 2. Multi-token input merge + exact cover (zero token change)
// ---------------------------------------------------------------------------

#[test]
fn multi_token_inputs_merge_and_exact_cover() {
    let sender = lock_of(0x11);
    let recip_a = lock_from_args([0x22; 20]);
    let recip_b = lock_from_args([0x33; 20]);
    let claims = vec![cwbtc_claim(1, [0x22; 20]), cwbtc_claim(2, [0x33; 20])];

    // Three small inputs (50 + 80 + 100 = 230) merge to pay 200 cWBTC,
    // leaving 30 cWBTC of token change.
    let t1 = live_cell(1, &sender, Some(cwbtc_type_script()), 200, Some(5_000_000_000));
    let t2 = live_cell(2, &sender, Some(cwbtc_type_script()), 200, Some(8_000_000_000));
    let t3 = live_cell(3, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100));
    let plain = live_cell(4, &sender, None, 5_000, None);
    let built = build_signed_cwbtc_tx(
        &sender,
        &key(0x11),
        None,
        vec![t1.clone(), t2.clone(), t3.clone()],
        vec![plain.clone()],
        &claims,
        CKB_SHANNONS / 100,
    )
    .unwrap()
    .unwrap();
    let tx = ckb_types::packed::Transaction::from_slice(&built.tx_hex).unwrap().into_view();
    assert!(verify_hot_wallet_signature(&tx, &sender).unwrap());
    assert_eq!(built.inputs.len(), 4, "3 merged token inputs + 1 plain CKB input");
    let map = cell_map(&[&t1, &t2, &t3, &plain]);
    validate_cwbtc_tx(&tx, &sender, &claims, &map, CKB_SHANNONS / 100).unwrap();
    assert_eq!(outputs_by_lock(&tx, &recip_a).len(), 1);
    assert_eq!(outputs_by_lock(&tx, &recip_b).len(), 1);
    let change: u128 = outputs_by_lock(&tx, &sender)
        .into_iter()
        .filter(|(o, _)| o.type_().to_opt().as_ref() == Some(&cwbtc_type_script()))
        .map(|(_, d)| token_amount(&d).unwrap())
        .sum();
    assert_eq!(change, 3_000_000_000);

    // Exact cover: two 100-cWBTC cells pay two recipients with 0 token change.
    let exact = build_signed_cwbtc_tx(
        &sender,
        &key(0x11),
        None,
        vec![
            live_cell(11, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
            live_cell(12, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        ],
        vec![live_cell(13, &sender, None, 1_000, None)],
        &claims,
        CKB_SHANNONS / 100,
    )
    .unwrap()
    .unwrap();
    let tx2 = ckb_types::packed::Transaction::from_slice(&exact.tx_hex).unwrap().into_view();
    let map2 = cell_map(&[&live_cell(11, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100)), &live_cell(12, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100)), &live_cell(13, &sender, None, 1_000, None)]);
    validate_cwbtc_tx(&tx2, &sender, &claims, &map2, CKB_SHANNONS / 100).unwrap();
    let zero_change: u128 = outputs_by_lock(&tx2, &sender)
        .into_iter()
        .filter(|(o, _)| o.type_().to_opt().as_ref() == Some(&cwbtc_type_script()))
        .map(|(_, d)| token_amount(&d).unwrap())
        .sum();
    assert_eq!(zero_change, 0);
}

// ---------------------------------------------------------------------------
// 3. Insufficient CKB capacity / token balance -> Ok(None) (stay queued)
// ---------------------------------------------------------------------------

#[test]
fn insufficient_ckb_capacity_and_tokens_stay_queued() {
    let sender = lock_of(0x11);
    let claims1 = vec![cwbtc_claim(1, [0x22; 20])];
    let claims2 = vec![cwbtc_claim(1, [0x22; 20]), cwbtc_claim(2, [0x33; 20])];

    // Only a 200 CKB token cell: covers the 200 CKB recipient output but not
    // the 146 CKB token-change cell + 61 CKB plain change + fee.
    let single = build_signed_cwbtc_tx(
        &sender,
        &key(0x11),
        None,
        vec![live_cell(1, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100))],
        vec![],
        &claims1,
        CKB_SHANNONS / 100,
    )
    .unwrap();
    assert!(single.is_none(), "insufficient CKB capacity must keep claim queued");

    // Two 200-CKB token cells (400 CKB) pay two 200-CKB recipients but leave
    // no CKB for the 146-CKB token change + 61-CKB plain change + fee.
    let two_tokens = build_signed_cwbtc_tx(
        &sender,
        &key(0x11),
        None,
        vec![
            live_cell(1, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
            live_cell(2, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        ],
        vec![],
        &claims2,
        CKB_SHANNONS / 100,
    )
    .unwrap();
    assert!(two_tokens.is_none(), "token capacity alone cannot pay change + fee");

    // Plenty of token amount (1,000 cWBTC) but still only 200 CKB capacity.
    let rich_token_poor_ckb = build_signed_cwbtc_tx(
        &sender,
        &key(0x11),
        None,
        vec![live_cell(1, &sender, Some(cwbtc_type_script()), 200, Some(1_000_000_000_000))],
        vec![],
        &claims1,
        CKB_SHANNONS / 100,
    )
    .unwrap();
    assert!(rich_token_poor_ckb.is_none());

    // Insufficient token balance (100 cWBTC for two 100-cWBTC claims).
    let poor_token = build_signed_cwbtc_tx(
        &sender,
        &key(0x11),
        None,
        vec![live_cell(1, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100))],
        vec![live_cell(2, &sender, None, 10_000, None)],
        &claims2,
        CKB_SHANNONS / 100,
    )
    .unwrap();
    assert!(poor_token.is_none());
}

// ---------------------------------------------------------------------------
// 4. Recipient / fee-cap / tamper validation
// ---------------------------------------------------------------------------

#[test]
fn recipient_fee_cap_and_tamper_checks() {
    let sender = lock_of(0x11);
    let token = live_cell(1, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100));
    let plain = live_cell(2, &sender, None, 1_000, None);
    let claims = vec![cwbtc_claim(1, [0x22; 20])];

    // Fee cap below the computed fee refuses construction.
    let err = build_signed_cwbtc_tx(
        &sender,
        &key(0x11),
        None,
        vec![token.clone()],
        vec![plain.clone()],
        &claims,
        500, // 500 shannons cap < ~1,300 shannons actual fee
    )
    .unwrap_err();
    assert!(matches!(err, PudgeError::FeeTooHigh { .. }), "{err}");

    // Wrong asset / wrong amount / non-standard lock.
    let mut bad_asset = claims[0].clone();
    bad_asset.asset = "ckb".into();
    assert!(cwbtc_recipient_outputs(&[bad_asset]).is_err());
    let mut bad_amount = claims[0].clone();
    bad_amount.amount_base = 99 * 100_000_000;
    assert!(cwbtc_recipient_outputs(&[bad_amount]).is_err());
    let mut bad_lock = claims[0].clone();
    bad_lock.lock_hash_type = 0;
    assert!(cwbtc_recipient_outputs(&[bad_lock]).is_err());

    // Tampered recipient token amount is caught by post-build validation.
    let built = build_signed_cwbtc_tx(
        &sender,
        &key(0x11),
        None,
        vec![token.clone()],
        vec![plain.clone()],
        &claims,
        CKB_SHANNONS / 100,
    )
    .unwrap()
    .unwrap();
    let tx = ckb_types::packed::Transaction::from_slice(&built.tx_hex).unwrap().into_view();
    let map = cell_map(&[&token, &plain]);
    let mut tampered_data = tx.outputs_data().into_iter().collect::<Vec<_>>();
    tampered_data[0] = Bytes::from(50_000_000_000u128.to_le_bytes().to_vec()).pack();
    let tampered = tx
        .as_advanced_builder()
        .set_outputs_data(tampered_data)
        .build();
    assert!(validate_cwbtc_tx(&tampered, &sender, &claims, &map, CKB_SHANNONS / 100).is_err());

    // A signed tx spending a cell outside the verified wallet set is rejected.
    let mut foreign_map = map.clone();
    foreign_map.clear();
    assert!(validate_cwbtc_tx(&tx, &sender, &claims, &foreign_map, CKB_SHANNONS / 100).is_err());

    // Missing cWBTC cell dep is rejected.
    let no_dep = tx.as_advanced_builder().set_cell_deps(vec![]).build();
    assert!(validate_cwbtc_tx(&no_dep, &sender, &claims, &cell_map(&[&token, &plain]), CKB_SHANNONS / 100).is_err());
    assert_eq!(cwbtc_cell_dep().dep_type(), ckb_types::core::DepType::Code.into());
}

// ---------------------------------------------------------------------------
// 5. Offline stub Pudge JSON-RPC: full engine + occupancy skip + wallet split
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct StubPudge {
    chain: String,
    genesis: String,
    cells: Arc<Mutex<Vec<LiveCell>>>,
}

fn write_key_file(dir: &std::path::Path, name: &str, sk: &SecretKey) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        serde_json::to_string(&faucet::pudge::PudgeSecretsFile {
            private_key: format!("0x{}", hex::encode(&sk.secret_bytes())),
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

fn stub_genesis_block() -> Value {
    let script = json!({"code_hash": format!("0x{}", "00".repeat(32)), "hash_type": "type", "args": "0x"});
    let cell = |t: Value| json!({"capacity": "0x0", "lock": script, "type": t});
    let tx = |outputs: Vec<Value>| json!({
        "hash": format!("0x{}", "55".repeat(32)), "version": "0x0", "cell_deps": [], "header_deps": [],
        "inputs": [{"previous_output": {"tx_hash": format!("0x{}", "00".repeat(32)), "index": "0xffffffff"}, "since": "0x0"}],
        "outputs": outputs,
        "outputs_data": vec!["0x", "0x"],
        "witnesses": []
    });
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

async fn stub_rpc_server(stub: StubPudge) -> (String, tokio::task::JoinHandle<()>) {
    async fn handler(State(stub): State<StubPudge>, Json(req): Json<Value>) -> Json<Value> {
        let method = req["method"].as_str().unwrap_or("");
        let params = req["params"].as_array().cloned().unwrap_or_default();
        let result = match method {
            "get_blockchain_info" => json!({
                "chain": stub.chain, "alerts": [], "difficulty": "0x1", "epoch": "0x1",
                "is_initial_block_download": false, "median_time": "0x1"
            }),
            "get_block_hash" => json!(stub.genesis),
            "get_block_by_number" => stub_genesis_block(),
            "get_indexer_tip" => json!({"block_hash": format!("0x{}", "11".repeat(32)), "block_number": "0x1000"}),
            "get_cells" => {
                let script: Script = serde_json::from_value::<ckb_jsonrpc_types::Script>(params[0]["script"].clone())
                    .unwrap()
                    .into();
                let objects: Vec<Value> = stub.cells.lock().unwrap().iter().filter(|c| c.output.lock() == script).map(|c| {
                    let cap: u64 = c.output.capacity().unpack();
                    let t = c.output.type_().to_opt().map(|s| serde_json::to_value(ckb_jsonrpc_types::Script::from(s)).unwrap()).unwrap_or(Value::Null);
                    json!({
                        "block_number": "0x10",
                        "out_point": {"index": "0x0", "tx_hash": format!("0x{}", hex::encode(c.out_point.tx_hash().as_slice()))},
                        "output": {
                            "capacity": format!("0x{cap:x}"),
                            "lock": serde_json::to_value(ckb_jsonrpc_types::Script::from(c.output.lock())).unwrap(),
                            "type": t,
                        },
                        "output_data": format!("0x{}", hex::encode(c.output_data.as_ref())),
                        "tx_index": "0x0"
                    })
                }).collect();
                json!({"last_cursor": "0x", "objects": objects})
            }
            "get_live_cell" => {
                let hash = params[0]["tx_hash"].as_str().unwrap().trim_start_matches("0x");
                let idx = u32::from_str_radix(params[0]["index"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                let found = stub.cells.lock().unwrap().iter().find(|c| {
                    hex::encode(c.out_point.tx_hash().as_slice()) == hash
                        && u32::from(c.out_point.index()) == idx
                }).cloned();
                match found {
                    Some(c) => json!({
                        "status": "live",
                        "block_hash": format!("0x{}", "22".repeat(32)),
                        "cell": {
                            "output": {
                                "capacity": format!("0x{:x}", { let v: u64 = c.output.capacity().unpack(); v }),
                                "lock": serde_json::to_value(ckb_jsonrpc_types::Script::from(c.output.lock())).unwrap(),
                                "type": c.output.type_().to_opt().map(|s| serde_json::to_value(ckb_jsonrpc_types::Script::from(s)).unwrap()).unwrap_or(Value::Null),
                            },
                            "data": {"content": format!("0x{}", hex::encode(c.output_data.as_ref())), "hash": format!("0x{}", "33".repeat(32))}
                        }
                    }),
                    None => json!({"status": "dead", "cell": null}),
                }
            }
            "estimate_cycles" => json!({"cycles": "0x19639f"}), // 1,663,103 cycles -> weight ~283B
            other => json!({"error": format!("unexpected {other}")}),
        };
        Json(json!({"jsonrpc": "2.0", "id": req["id"].clone(), "result": result}))
    }
    let app = Router::new().route("/", post(handler)).with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn dual_engine_wallet_isolation_and_occupied_skip() {
    let dir = std::env::temp_dir().join(format!("faucet-cwbtc-stub-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ckb_key_path = write_key_file(&dir, "ckb.json", &key(0x41));
    let cwbtc_key_path = write_key_file(&dir, "cwbtc.json", &key(0x42));

    let ckb_lock = lock_of(0x41);
    let cwbtc_lock = lock_of(0x42);
    assert_ne!(ckb_lock, cwbtc_lock);

    // cWBTC wallet has: occupied 100 cWBTC cell #1, unoccupied 100 cWBTC cell #2,
    // occupied plain CKB cell #3, unoccupied plain CKB cell #4, plus a CKB-wallet
    // cell #5 that must never be used by the cWBTC engine.
    let cells = vec![
        live_cell(1, &cwbtc_lock, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        live_cell(2, &cwbtc_lock, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        live_cell(3, &cwbtc_lock, None, 10_000, None),
        live_cell(4, &cwbtc_lock, None, 10_000, None),
        live_cell(5, &ckb_lock, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
    ];
    let url = stub_rpc_server(StubPudge {
        chain: "ckb_testnet".into(),
        genesis: faucet::pudge::PUDGE_GENESIS_HASH.into(),
        cells: Arc::new(Mutex::new(cells)),
    })
    .await;

    // Same wallet for CKB and cWBTC is refused.
    let cfg = PudgeConfig {
        rpc: url.0.clone(),
        indexer: url.0.clone(),
        secrets_path: ckb_key_path.clone(),
        ..Default::default()
    };
    let same_err = tokio::task::spawn_blocking({
        let cfg = cfg.clone();
        move || PudgeRealEngine::connect(&cfg, Some(&cfg.clone()))
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(same_err.to_string().contains("different from the native CKB hot wallet"));

    // Real engine with two distinct 0600 key files connects.
    let engine = tokio::task::spawn_blocking({
        let cfg = cfg.clone();
        let cwbtc_key_path = cwbtc_key_path.clone();
        move || {
            let cw_cfg = PudgeConfig {
                secrets_path: cwbtc_key_path,
                ..cfg.clone()
            };
            PudgeRealEngine::connect(&cfg, Some(&cw_cfg))
        }
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(engine.ckb_wallet_address(), pudge_address_of_lock(&ckb_lock));
    assert_eq!(engine.cwbtc_wallet_address().unwrap(), pudge_address_of_lock(&cwbtc_lock));
    assert!(engine.supports(faucet::Asset::Ckb) && engine.supports(faucet::Asset::Cwbtc));

    // Claim a dedicated DB for real mode, record occupancies for #1 (token)
    // and #3 (plain CKB), then build a cWBTC batch for 2 recipients.
    let db = temp_db("dual-stub");
    let state = Arc::new(
        FaucetState {
            pool: connect(&db).await.unwrap(),
            now: Arc::new(|| T0),
            quotas: QuotaConfig::default(),
            mode: ServiceMode::PudgeReal,
            cwbtc_real: true,
        }
        .with_cwbtc_real(true),
    );
    faucet::claim_sender_mode(&state.pool, SENDER_MODE_PUDGE_REAL).await.unwrap();
    let batch_id: i64 = sqlx::query("INSERT INTO batches (asset, tx_hash, tx_hex, status, created_at) VALUES ('cwbtc', ?, x'00', 'confirmed', 1)")
        .bind(format!("0x{}", "aa".repeat(32)))
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
    for tag in [1u8, 3u8] {
        sqlx::query("INSERT INTO input_occupancies (batch_id, tx_hash, output_index, created_at) VALUES (?, ?, 0, 1)")
            .bind(batch_id)
            .bind([tag; 32].as_slice())
            .execute(&state.pool)
            .await
            .unwrap();
    }

    let claims = vec![cwbtc_claim(1, [0x51; 20])];
    let built = engine.build_tx(&state, &claims).await.unwrap().unwrap();
    let spent: Vec<(String, i64)> = built.inputs.iter().map(|i| (hex::encode(&i.tx_hash), i.output_index)).collect();
    assert_eq!(spent, vec![(hex::encode(&[2u8; 32]), 0), (hex::encode(&[4u8; 32]), 0)]);
    assert_eq!(built.inputs.len(), 2, "occupied #1/#3 and foreign #5 never used");
    let tx = ckb_types::packed::Transaction::from_slice(&built.tx_hex).unwrap().into_view();
    assert!(verify_hot_wallet_signature(&tx, &cwbtc_lock).unwrap());

    std::fs::remove_file(&db).ok();
    std::fs::remove_dir_all(&dir).ok();
    url.1.abort();
}

// ---------------------------------------------------------------------------
// 6. Prefix selection, independent fee cap, strict 1-to-1 recipient match
// ---------------------------------------------------------------------------

#[test]
fn cwbtc_prefix_selection_and_duplicate_recipient_outputs() {
    let sender = lock_of(0x11);
    let tokens = vec![
        live_cell(1, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        live_cell(2, &sender, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
    ];
    let plain = vec![live_cell(3, &sender, None, 10_000, None)];
    let claims = vec![
        cwbtc_claim(1, [0x21; 20]),
        cwbtc_claim(2, [0x22; 20]),
        cwbtc_claim(3, [0x23; 20]),
    ];
    assert_eq!(select_cwbtc_prefix(&claims, &tokens, &plain), 2, "200 cWBTC funds only 2 of 3 queued claims");
    assert_eq!(select_cwbtc_prefix(&claims, &tokens, &[]), 0, "400 CKB token capacity alone cannot fund 2 recipients + changes");
    assert_eq!(select_cwbtc_prefix(&[], &tokens, &plain), 0);

    // Strict 1-to-1 recipient output matching: dropping one of two identical
    // recipient outputs is caught even when the other output matches.
    let dup_claims = vec![cwbtc_claim(1, [0x24; 20]), cwbtc_claim(2, [0x24; 20])];
    let built = build_signed_cwbtc_tx(
        &sender, &key(0x11), None, tokens.clone(), plain.clone(), &dup_claims, CKB_SHANNONS / 100,
    ).unwrap().unwrap();
    let tx = ckb_types::packed::Transaction::from_slice(&built.tx_hex).unwrap().into_view();
    let map = cell_map(&[&tokens[0], &tokens[1], &plain[0]]);
    validate_cwbtc_tx(&tx, &sender, &dup_claims, &map, CKB_SHANNONS / 100).unwrap();
    // Drop one recipient output: remaining becomes 1 -> rejected.
    let outputs = tx.outputs().into_iter().collect::<Vec<_>>();
    let datas = tx.outputs_data().into_iter().collect::<Vec<_>>();
    let truncated = tx.as_advanced_builder()
        .set_outputs(vec![outputs[1].clone(), outputs[2].clone(), outputs[3].clone()])
        .set_outputs_data(vec![datas[1].clone(), datas[2].clone(), datas[3].clone()])
        .build();
    assert!(validate_cwbtc_tx(&truncated, &sender, &dup_claims, &map, CKB_SHANNONS / 100).is_err());
}

#[tokio::test]
async fn dual_engine_independent_cwbtc_fee_cap() {
    let dir = std::env::temp_dir().join(format!("faucet-cwbtc-feecap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ckb_key_path = write_key_file(&dir, "ckb.json", &key(0x41));
    let cwbtc_key_path = write_key_file(&dir, "cwbtc.json", &key(0x42));
    let cwbtc_lock = lock_of(0x42);
    let cells = vec![
        live_cell(1, &cwbtc_lock, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        live_cell(2, &cwbtc_lock, None, 10_000, None),
    ];
    let url = stub_rpc_server(StubPudge {
        chain: "ckb_testnet".into(),
        genesis: faucet::pudge::PUDGE_GENESIS_HASH.into(),
        cells: Arc::new(Mutex::new(cells)),
    }).await;
    let engine = tokio::task::spawn_blocking({
        let url = url.0.clone();
        move || {
            let ckb_cfg = PudgeConfig {
                rpc: url.clone(), indexer: url.clone(), secrets_path: ckb_key_path,
                max_fee_shannons: CKB_SHANNONS / 100, ..Default::default()
            };
            let cw_cfg = PudgeConfig {
                rpc: url.clone(), indexer: url, secrets_path: cwbtc_key_path,
                max_fee_shannons: 500, // 500 shannons: stricter than the ~1,300-shannon batch fee
                ..Default::default()
            };
            PudgeRealEngine::connect(&ckb_cfg, Some(&cw_cfg))
        }
    }).await.unwrap().unwrap();

    let db = temp_db("dual-fee-cap");
    let state = Arc::new(FaucetState {
        pool: connect(&db).await.unwrap(),
        now: Arc::new(|| T0),
        quotas: QuotaConfig::default(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: true,
    });
    let err = engine.build_tx(&state, &[cwbtc_claim(1, [0x51; 20])]).await.unwrap_err();
    assert!(err.to_string().contains("exceeds cap 500"), "independent cWBTC fee cap must apply: {err}");
    std::fs::remove_file(&db).ok();
    std::fs::remove_dir_all(&dir).ok();
    url.1.abort();
}

// ---------------------------------------------------------------------------
// 7. Dual-asset real intake, /api/config and existing real CKB data query
// ---------------------------------------------------------------------------

async fn post_claim(app: &Router, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/api/claims")
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 99)), 0)))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn get_config(app: &Router) -> Value {
    let req = Request::builder().uri("/api/config").body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn dual_real_intake_config_and_existing_ckb_query() {
    let db = temp_db("dual-intake");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = Arc::new(
        FaucetState {
            pool: connect(&db).await.unwrap(),
            now: {
                let clock = clock.clone();
                Arc::new(move || clock.load(Ordering::SeqCst))
            },
            quotas: QuotaConfig::default(),
            mode: ServiceMode::PudgeReal,
            cwbtc_real: false,
        }
        .with_cwbtc_real(true),
    );
    faucet::claim_sender_mode(&state.pool, SENDER_MODE_PUDGE_REAL).await.unwrap();

    // Existing real CKB batch + confirmed claim (from before cWBTC was enabled).
    let recip = LockScript::short_address(&[0x77; 20]);
    let batch_id: i64 = sqlx::query("INSERT INTO batches (asset, tx_hash, tx_hex, status, created_at, confirmed_at) VALUES ('ckb', ?, x'00', 'confirmed', 1, 2)")
        .bind(format!("0x{}", "bb".repeat(32)))
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
    sqlx::query("INSERT INTO claims (asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, amount_base, source_ip, status, created_at, batch_id) VALUES ('ckb', 'old-ckb-1', ?, ?, 1, ?, 10000, '192.0.2.1', 'confirmed', 1, ?)")
        .bind(&recip)
        .bind(SIGHASH_CODE_HASH.as_slice())
        .bind([0x77; 20].as_slice())
        .bind(batch_id)
        .execute(&state.pool)
        .await
        .unwrap();

    let app = router(state.clone());
    let cfg = get_config(&app).await;
    assert_eq!(cfg["mode"], "pudge-real");
    assert_eq!(cfg["assets"], json!(["ckb", "cwbtc"]));

    let (s, b) = post_claim(&app, json!({
        "asset": "cwbtc", "address": LockScript::short_address(&[0x78; 20]), "amount": 100, "request_id": "dual-cw-1"
    })).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // Restarting the same real DB with the sender enabled (after intake-only
    // --no-sender accepted rows) must still pass the real-mode guard.
    faucet::claim_sender_mode(&state.pool, SENDER_MODE_PUDGE_REAL)
        .await
        .expect("same real mode re-claim succeeds after intake rows");

    let req = Request::builder().uri("/api/claims/1").body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let old: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(old["asset"], "ckb");
    assert_eq!(old["status"], "confirmed");
    assert_eq!(old["tx_hash"], format!("0x{}", "bb".repeat(32)));

    // Mock guard still refuses the real DB.
    let err = faucet::claim_sender_mode(&state.pool, SENDER_MODE_MOCK).await.unwrap_err();
    assert!(err.to_string().contains("conflict"));
    std::fs::remove_file(&db).ok();
}
