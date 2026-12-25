//! Offline verification of the real Pudge cWBTC sender module
//! (`faucet/src/pudge_cwbtc.rs`). Exercises the actual ckb-sdk 5.1.0
//! `SudtTransactionBuilder` + `TransactionSigner` path with no external
//! network:
//!   * token change and multi-token-input merging / exact cover;
//!   * insufficient CKB capacity and insufficient token balance -> stay queued;
//!   * occupied outpoints skipped (token + plain CKB cells) against SQLite;
//!   * CKB / cWBTC hot-wallet isolation and recipient / fee / tamper checks;
//!   * dual-asset real intake + `/api/config` + existing real CKB data query;
//!   * restart recovery (architecture §6–§7): real cWBTC batch persisted,
//!     first `send_transaction` times out and the node then reports not
//!     found -> reopening the same SQLite file replays the exact persisted
//!     bytes/hash after backoff and confirms under the original hash;
//!   * lagging indexer (architecture §5/§7): while in-flight batches are
//!     `broadcast` or `batched`, a lagging index (and lagging `get_live_cell`)
//!     still serves their already-spent token + plain CKB cells and omits
//!     their change outputs — subsequent batches never reuse those inputs,
//!     and claims stay `queued` once unoccupied inventory runs out.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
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
use faucet::engine::TxEngine;
use faucet::pudge::{PudgeConfig, PudgeError, PudgeNode, CKB_SHANNONS};
use faucet::pudge_cwbtc::{
    build_signed_cwbtc_tx, cwbtc_cell_dep, cwbtc_recipient_outputs, cwbtc_type_script,
    pudge_address_of_lock, select_cwbtc_prefix, token_amount, validate_cwbtc_tx,
    verify_hot_wallet_signature, PudgeCwbtcEngine, PudgeRealEngine, RECIPIENT_CAPACITY_SHANNONS,
};
use faucet::routes::router;
use faucet::sender::{Sender, SenderConfig};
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
    send_gate: Option<Arc<StubSendGate>>,
    index_lag: Option<Arc<StubIndexLag>>,
}

/// Scriptable lagging-index state for the multi-batch in-flight regression:
/// while `active`, `get_cells` keeps returning the pre-spend wallet snapshot
/// (including outpoints already spent by in-flight batches) and omits their
/// change outputs, while `get_live_cell` also keeps reporting those spent
/// outpoints as `live`. Accepted mempool hashes still report `Pending` so
/// `broadcast` batches stay unconfirmed without resends. Once `active` is
/// cleared, spent outpoints disappear from `get_cells` and report `dead` in
/// `get_live_cell` (change-output replenishment is not modelled).
///
/// Note: because the sender persists `input_occupancies` BEFORE broadcasting,
/// the engine filters these outpoints in SQLite before `verify_candidate`
/// ever calls `get_live_cell` — the lagging `get_live_cell` branch is kept
/// as a defensive model, not as the primary line of defence under test.
#[derive(Default)]
struct StubIndexLag {
    active: AtomicBool,
    mempool_hashes: Mutex<HashSet<String>>,
    spent_outpoints: Mutex<HashSet<String>>,
    served_spent_cells: AtomicI64,
}

impl StubIndexLag {
    fn lagging() -> Self {
        Self {
            active: AtomicBool::new(true),
            ..Self::default()
        }
    }

    fn served_spent_cells(&self) -> i64 {
        self.served_spent_cells.load(Ordering::SeqCst)
    }
}

fn outpoint_key(op: &OutPoint) -> String {
    let idx: u32 = op.index().unpack();
    format!("{}:{idx}", hex::encode(op.tx_hash().as_slice()))
}

/// Scriptable loopback broadcast/status state for the restart-recovery
/// regression: records every `send_transaction` payload, fails the first
/// send with HTTP 504 (upstream timeout; node keeps no record of the tx),
/// and later reports the replayed hash as committed.
#[derive(Default)]
struct StubSendGate {
    sent_params: Mutex<Vec<Value>>,
    timeout_next_send: AtomicBool,
    committed: AtomicBool,
}

impl StubSendGate {
    fn sent_params(&self) -> Vec<Value> {
        self.sent_params.lock().unwrap().clone()
    }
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
    async fn handler(State(stub): State<StubPudge>, Json(req): Json<Value>) -> axum::response::Response {
        let method = req["method"].as_str().unwrap_or("");
        let params = req["params"].as_array().cloned().unwrap_or_default();
        if method == "send_transaction" {
            if let Some(gate) = &stub.send_gate {
                gate.sent_params.lock().unwrap().push(req["params"].clone());
                if gate.timeout_next_send.swap(false, Ordering::SeqCst) {
                    // Upstream node timeout behind the RPC endpoint: no JSON-RPC
                    // result reaches the sender, and the node never saw the tx.
                    return (
                        StatusCode::GATEWAY_TIMEOUT,
                        "stub upstream send_transaction timeout",
                    )
                        .into_response();
                }
            }
            if let Some(lag) = &stub.index_lag {
                let json_tx: ckb_jsonrpc_types::Transaction =
                    serde_json::from_value(params[0].clone()).unwrap();
                let packed: ckb_types::packed::Transaction = json_tx.into();
                let view = packed.into_view();
                let hash = format!("0x{}", hex::encode(view.hash().as_slice()));
                lag.mempool_hashes.lock().unwrap().insert(hash);
                let mut spent = lag.spent_outpoints.lock().unwrap();
                for input in view.inputs() {
                    spent.insert(outpoint_key(&input.previous_output()));
                }
            }
        }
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
                let wallet_cells = stub.cells.lock().unwrap();
                if let Some(lag) = &stub.index_lag {
                    if lag.active.load(Ordering::SeqCst) {
                        let spent = lag.spent_outpoints.lock().unwrap();
                        let served = wallet_cells.iter().filter(|c| {
                            c.output.lock() == script && spent.contains(&outpoint_key(&c.out_point))
                        }).count() as i64;
                        lag.served_spent_cells.fetch_add(served, Ordering::SeqCst);
                    }
                }
                let objects: Vec<Value> = wallet_cells.iter().filter(|c| {
                    if c.output.lock() != script {
                        return false;
                    }
                    if let Some(lag) = &stub.index_lag {
                        if !lag.active.load(Ordering::SeqCst)
                            && lag.spent_outpoints.lock().unwrap().contains(&outpoint_key(&c.out_point))
                        {
                            return false;
                        }
                    }
                    true
                }).map(|c| {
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
                let caught_up_and_spent = stub.index_lag.as_ref().is_some_and(|lag| {
                    !lag.active.load(Ordering::SeqCst)
                        && lag.spent_outpoints.lock().unwrap().contains(format!("{hash}:{idx}").as_str())
                });
                let found = if caught_up_and_spent { None } else { found };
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
            "send_transaction" => {
                json!(sent_tx_hash(&Value::Array(params.clone())))
            }
            "get_transaction" => {
                let requested: ckb_types::H256 = serde_json::from_value(params[0].clone()).unwrap();
                let req_hash = format!("0x{}", hex::encode(requested.as_bytes()));
                let in_mempool = stub.index_lag.as_ref().is_some_and(|lag| {
                    lag.mempool_hashes.lock().unwrap().contains(&req_hash)
                });
                let committed = stub.send_gate.as_ref().is_some_and(|gate| {
                    gate.committed.load(Ordering::SeqCst)
                        && (in_mempool
                            || gate.sent_params.lock().unwrap().last().is_some_and(|p| {
                                sent_tx_hash(p) == req_hash
                            }))
                });
                if committed {
                    serde_json::to_value(ckb_jsonrpc_types::TransactionWithStatusResponse {
                        transaction: None,
                        cycles: None,
                        time_added_to_pool: None,
                        tx_status: ckb_jsonrpc_types::TxStatus::committed(
                            0x100u64.into(),
                            ckb_types::H256::from([0x22u8; 32]),
                            0u32.into(),
                        ),
                        fee: None,
                        min_replace_fee: None,
                    })
                    .unwrap()
                } else if in_mempool {
                    serde_json::to_value(ckb_jsonrpc_types::TransactionWithStatusResponse {
                        transaction: None,
                        cycles: None,
                        time_added_to_pool: Some(0x100u64.into()),
                        tx_status: ckb_jsonrpc_types::TxStatus::pending(),
                        fee: None,
                        min_replace_fee: None,
                    })
                    .unwrap()
                } else {
                    // Definitively not in mempool or chain.
                    Value::Null
                }
            }
            other => json!({"error": format!("unexpected {other}")}),
        };
        Json(json!({"jsonrpc": "2.0", "id": req["id"].clone(), "result": result})).into_response()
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
        send_gate: None,
        index_lag: None,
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
        send_gate: None,
        index_lag: None,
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
    post_claim_from(app, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 99)), body).await
}

async fn post_claim_from(app: &Router, ip: IpAddr, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/api/claims")
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::new(ip, 0)))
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

// ---------------------------------------------------------------------------
// 8. Restart recovery with the REAL cWBTC engine + PudgeNode (architecture §6–§7)
// ---------------------------------------------------------------------------

async fn real_state(db: &str, clock: Arc<AtomicI64>) -> Arc<FaucetState> {
    let state = Arc::new(FaucetState {
        pool: connect(db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: true,
    });
    faucet::claim_sender_mode(&state.pool, SENDER_MODE_PUDGE_REAL)
        .await
        .unwrap();
    state
}

async fn connect_dual_engine(url: &str, ckb_key: PathBuf, cwbtc_key: PathBuf) -> Arc<PudgeRealEngine> {
    let url = url.to_string();
    Arc::new(
        tokio::task::spawn_blocking(move || {
            let ckb_cfg = PudgeConfig {
                rpc: url.clone(), indexer: url.clone(), secrets_path: ckb_key,
                ..Default::default()
            };
            let cw_cfg = PudgeConfig {
                rpc: url.clone(), indexer: url, secrets_path: cwbtc_key,
                ..Default::default()
            };
            PudgeRealEngine::connect(&ckb_cfg, Some(&cw_cfg))
        })
        .await
        .unwrap()
        .unwrap(),
    )
}

fn recovery_sender_cfg() -> SenderConfig {
    SenderConfig {
        max_recipients: 100,
        poll_interval: Duration::from_millis(50),
        confirm_after: Duration::ZERO,
        replay_base: Duration::from_secs(30),
        replay_max: Duration::from_secs(300),
    }
}

/// Decode the `send_transaction` JSON params captured by the loopback stub
/// back into raw molecule bytes so the replay can be compared bit-for-bit
/// with the persisted signed cWBTC transaction.
fn sent_tx_bytes(params: &Value) -> Vec<u8> {
    let json_tx: ckb_jsonrpc_types::Transaction =
        serde_json::from_value(params[0].clone()).unwrap();
    let packed: ckb_types::packed::Transaction = json_tx.into();
    packed.into_view().data().as_bytes().to_vec()
}

fn sent_tx_hash(params: &Value) -> String {
    let json_tx: ckb_jsonrpc_types::Transaction =
        serde_json::from_value(params[0].clone()).unwrap();
    let packed: ckb_types::packed::Transaction = json_tx.into();
    format!("0x{}", hex::encode(packed.into_view().hash().as_slice()))
}

/// Single fault scenario over loopback JSON-RPC only: a real signed Pudge
/// cWBTC batch is persisted, its first `send_transaction` times out (HTTP
/// 504), and the node subsequently reports the hash as NOT FOUND. After a
/// sender restart reopening the SAME SQLite file, recovery must respect the
/// replay backoff, resend the exact persisted bytes/hash once due, keep
/// batch membership and input occupancy intact without a duplicate batch,
/// and confirm the claims under the original hash once the node commits.
#[tokio::test]
async fn restart_after_send_timeout_replays_persisted_cwbtc_tx() {
    let dir = std::env::temp_dir().join(format!(
        "faucet-cwbtc-replay-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let ckb_key_path = write_key_file(&dir, "ckb.json", &key(0x41));
    let cwbtc_key_path = write_key_file(&dir, "cwbtc.json", &key(0x42));
    let cwbtc_lock = lock_of(0x42);

    // Two 100-cWBTC cells (exact cover) + one plain CKB capacity/fee cell.
    let cells = vec![
        live_cell(1, &cwbtc_lock, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        live_cell(2, &cwbtc_lock, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        live_cell(3, &cwbtc_lock, None, 10_000, None),
    ];
    let gate = Arc::new(StubSendGate {
        sent_params: Mutex::new(Vec::new()),
        timeout_next_send: AtomicBool::new(true),
        committed: AtomicBool::new(false),
    });
    let (url, server) = stub_rpc_server(StubPudge {
        chain: "ckb_testnet".into(),
        genesis: faucet::pudge::PUDGE_GENESIS_HASH.into(),
        cells: Arc::new(Mutex::new(cells)),
        send_gate: Some(gate.clone()),
        index_lag: None,
    })
    .await;
    let node = Arc::new(PudgeNode::from_rpc(url.clone()).unwrap());

    let db = temp_db("cwbtc-restart-replay");
    let clock = Arc::new(AtomicI64::new(T0));
    let state1 = real_state(&db, clock.clone()).await;
    let app1 = router(state1.clone());
    let mut claim_ids = Vec::new();
    for (i, tag) in [0x61u8, 0x62u8].into_iter().enumerate() {
        let (status, body) = post_claim_from(
            &app1,
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20 + i as u8)),
            json!({
                "asset": "cwbtc",
                "address": LockScript::short_address(&[tag; 20]),
                "amount": 100,
                "request_id": format!("replay-cw-{i}"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        claim_ids.push(body["id"].as_i64().unwrap());
    }

    // Process 1: real SDK build + sign, persist before broadcast, then the
    // first send_transaction times out on the loopback stub.
    let engine1 = connect_dual_engine(&url, ckb_key_path.clone(), cwbtc_key_path.clone()).await;
    let sender1 = Sender::new(
        state1.clone(),
        node.clone(),
        engine1,
        recovery_sender_cfg(),
    );
    let r1 = sender1.tick().await.unwrap();
    assert_eq!(r1.batches_created, 1);
    assert_eq!(r1.batches_broadcast, 0, "timed-out send is not a broadcast");
    assert_eq!(gate.sent_params().len(), 1, "first send reached the stub");

    let (tx_hash0, tx_hex0, status0): (String, Vec<u8>, String) = sqlx::query_as(
        "SELECT tx_hash, tx_hex, status FROM batches WHERE id = 1",
    )
    .fetch_one(&state1.pool)
    .await
    .unwrap();
    assert_eq!(status0, "batched");
    let attempts0: i64 = sqlx::query_scalar("SELECT send_attempts FROM batches WHERE id = 1")
        .fetch_one(&state1.pool)
        .await
        .unwrap();
    assert_eq!(attempts0, 1);
    let members0: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT id, status, batch_id FROM claims ORDER BY id",
    )
    .fetch_all(&state1.pool)
    .await
    .unwrap();
    let occupancies0: Vec<(Vec<u8>, i64)> = sqlx::query_as(
        "SELECT tx_hash, output_index FROM input_occupancies ORDER BY tx_hash, output_index",
    )
    .fetch_all(&state1.pool)
    .await
    .unwrap();
    assert_eq!(members0.len(), 2);
    assert_eq!(occupancies0.len(), 3);
    assert_eq!(sent_tx_bytes(&gate.sent_params()[0]), tx_hex0);

    // --- restart: close the pool, reopen the SAME SQLite file, and build a
    // fresh real engine + sender against the stub node (which still has no
    // record of the timed-out transaction).
    drop(sender1);
    drop(app1);
    state1.pool.close().await;
    drop(state1);

    let state2 = real_state(&db, clock.clone()).await;
    let app2 = router(state2.clone());
    let engine2 = connect_dual_engine(&url, ckb_key_path, cwbtc_key_path).await;
    let sender2 = Sender::new(
        state2.clone(),
        node.clone(),
        engine2,
        recovery_sender_cfg(),
    );

    // Inside the backoff window: definite NOT FOUND must NOT trigger an
    // immediate resend; persisted bytes, members and occupancy stay intact.
    let r2 = sender2.tick().await.unwrap();
    assert_eq!(r2.replays, 0);
    assert_eq!(r2.batches_created, 0);
    assert_eq!(gate.sent_params().len(), 1, "no short-poll resubmit");
    let (hash1, hex1, status1): (String, Vec<u8>, String) = sqlx::query_as(
        "SELECT tx_hash, tx_hex, status FROM batches WHERE id = 1",
    )
    .fetch_one(&state2.pool)
    .await
    .unwrap();
    assert_eq!((hash1, hex1, status1), (tx_hash0.clone(), tx_hex0.clone(), "batched".into()));

    // Advance past replay_base (30s): the exact persisted signed transaction
    // is replayed and adopted as broadcast.
    clock.store(T0 + 30, Ordering::SeqCst);
    let r3 = sender2.tick().await.unwrap();
    assert_eq!(r3.replays, 1);
    assert_eq!(r3.batches_created, 0);
    assert_eq!(r3.batches_broadcast, 1);
    let sent = gate.sent_params();
    assert_eq!(sent.len(), 2, "exactly one replay after the first timeout");
    assert_eq!(sent_tx_bytes(&sent[0]), tx_hex0);
    assert_eq!(sent_tx_bytes(&sent[1]), tx_hex0, "replayed full tx bytes identical");
    assert_eq!(sent[0], sent[1], "identical JSON-RPC transaction payload + hash");

    // Node confirms the hash: claims converge to confirmed under the
    // original hash, with no second batch and unchanged input occupancy.
    gate.committed.store(true, Ordering::SeqCst);
    let r4 = sender2.tick().await.unwrap();
    assert_eq!(r4.batches_confirmed, 1);
    assert_eq!(r4.batches_created, 0);
    assert_eq!(gate.sent_params().len(), 2, "no further sends after confirmation");

    let batch_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM batches")
        .fetch_one(&state2.pool)
        .await
        .unwrap();
    assert_eq!(batch_count, 1, "never regrouped into a duplicate batch");
    let (hash2, hex2, status2, attempts2): (String, Vec<u8>, String, i64) = sqlx::query_as(
        "SELECT tx_hash, tx_hex, status, send_attempts FROM batches WHERE id = 1",
    )
    .fetch_one(&state2.pool)
    .await
    .unwrap();
    assert_eq!(status2, "confirmed");
    assert_eq!(hash2, tx_hash0, "original hash preserved");
    assert_eq!(hex2, tx_hex0, "original signed bytes preserved");
    assert_eq!(attempts2, 2);

    let members2: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT id, status, batch_id FROM claims ORDER BY id",
    )
    .fetch_all(&state2.pool)
    .await
    .unwrap();
    assert_eq!(members2.len(), members0.len());
    for (member, (id0, _, batch0)) in members2.iter().zip(&members0) {
        assert_eq!(member.0, *id0);
        assert_eq!(member.1, "confirmed");
        assert_eq!(member.2, *batch0);
    }
    let occupancies2: Vec<(Vec<u8>, i64)> = sqlx::query_as(
        "SELECT tx_hash, output_index FROM input_occupancies ORDER BY tx_hash, output_index",
    )
    .fetch_all(&state2.pool)
    .await
    .unwrap();
    assert_eq!(occupancies2, occupancies0, "input occupancy unchanged");

    for (claim_id, tag) in claim_ids.iter().zip([0x61u8, 0x62u8]) {
        let req = Request::builder()
            .uri(format!("/api/claims/{claim_id}"))
            .body(Body::empty())
            .unwrap();
        let resp = app2.clone().oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "confirmed", "recipient {tag:#x}");
        assert_eq!(body["batch_status"], "confirmed");
        assert_eq!(body["tx_hash"], tx_hash0, "claim still linked to original hash");
    }

    drop(sender2);
    drop(app2);
    state2.pool.close().await;
    std::fs::remove_file(&db).ok();
    std::fs::remove_dir_all(&dir).ok();
    server.abort();
}

// ---------------------------------------------------------------------------
// 9. Lagging indexer: in-flight batches never have their inputs reused
// ---------------------------------------------------------------------------

async fn batch_input_set(state: &FaucetState, batch_id: i64) -> HashSet<String> {
    let rows: Vec<(Vec<u8>, i64)> = sqlx::query_as(
        "SELECT tx_hash, output_index FROM input_occupancies WHERE batch_id = ? ORDER BY tx_hash",
    )
    .bind(batch_id)
    .fetch_all(&state.pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(h, idx)| format!("{}:{idx}", hex::encode(&h)))
        .collect()
}

async fn claim_status(app: &Router, claim_id: i64) -> String {
    let req = Request::builder()
        .uri(format!("/api/claims/{claim_id}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    body["status"].as_str().unwrap().to_string()
}

/// Regression (architecture §5/§7): while real Pudge cWBTC batches are still
/// in flight (`broadcast` in mempool, or `batched` after an unconfirmed send
/// timeout), a lagging indexer still serves their already-spent token AND
/// plain CKB cells as live and omits their change outputs (and the node's
/// `get_live_cell` still says `live` for the spent outpoints). Every new
/// batch must rely on SQLite `input_occupancies` — never the lagging index —
/// so it only spends fresh unoccupied wallet cells; once unoccupied cells run
/// out, further claims stay `queued` instead of double-spending in-flight
/// inputs. (SQLite occupancy filters the spent outpoints before the engine
/// ever reaches its node `get_live_cell` re-check.)
#[tokio::test]
async fn lagging_index_never_reuses_in_flight_batch_inputs() {
    let dir = std::env::temp_dir().join(format!(
        "faucet-cwbtc-lag-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let ckb_key_path = write_key_file(&dir, "ckb.json", &key(0x41));
    let cwbtc_key_path = write_key_file(&dir, "cwbtc.json", &key(0x42));
    let cwbtc_lock = lock_of(0x42);

    // Six distinct wallet cells: three 100-cWBTC token cells (#1..#3) and
    // three 10,000-CKB plain cells (#4..#6). Candidate sorting prefers the
    // lower outpoint ids first, so without SQLite occupancy filtering every
    // batch would deterministically re-pick #1 + #4 from the lagging index.
    let cells = vec![
        live_cell(1, &cwbtc_lock, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        live_cell(2, &cwbtc_lock, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        live_cell(3, &cwbtc_lock, Some(cwbtc_type_script()), 200, Some(TOKEN_100)),
        live_cell(4, &cwbtc_lock, None, 10_000, None),
        live_cell(5, &cwbtc_lock, None, 10_000, None),
        live_cell(6, &cwbtc_lock, None, 10_000, None),
    ];
    let lag = Arc::new(StubIndexLag::lagging());
    let gate = Arc::new(StubSendGate::default());
    let (url, server) = stub_rpc_server(StubPudge {
        chain: "ckb_testnet".into(),
        genesis: faucet::pudge::PUDGE_GENESIS_HASH.into(),
        cells: Arc::new(Mutex::new(cells)),
        send_gate: Some(gate.clone()),
        index_lag: Some(lag.clone()),
    })
    .await;
    let node = Arc::new(PudgeNode::from_rpc(url.clone()).unwrap());

    let db = temp_db("cwbtc-lagging-index");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = real_state(&db, clock.clone()).await;
    let app = router(state.clone());
    let engine = connect_dual_engine(&url, ckb_key_path, cwbtc_key_path).await;
    let sender = Sender::new(
        state.clone(),
        node,
        engine,
        recovery_sender_cfg(),
    );

    // Batch 1: accepted into the mempool -> in-flight `broadcast`, spending
    // token #1 + plain CKB #4. The lagging indexer does not yet show the
    // spend or the batch's change outputs.
    let (s1, b1) = post_claim_from(
        &app,
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 31)),
        json!({"asset": "cwbtc", "address": LockScript::short_address(&[0x71; 20]), "amount": 100, "request_id": "lag-cw-1"}),
    )
    .await;
    assert_eq!(s1, StatusCode::OK, "{b1}");
    let claim1 = b1["id"].as_i64().unwrap();
    let r1 = sender.tick().await.unwrap();
    assert_eq!((r1.batches_created, r1.batches_broadcast), (1, 1));
    let inputs1 = batch_input_set(&state, 1).await;
    assert_eq!(
        inputs1,
        HashSet::from([format!("{}:0", hex::encode(&[1u8; 32])), format!("{}:0", hex::encode(&[4u8; 32]))]),
        "batch 1 spends token #1 + plain #4"
    );

    // Batch 2 while batch 1 is in flight and the index lags: the stub really
    // serves batch 1's spent cells again, yet batch 2 must pick #2 + #5.
    let served_before_b2 = lag.served_spent_cells();
    let (s2, b2) = post_claim_from(
        &app,
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 32)),
        json!({"asset": "cwbtc", "address": LockScript::short_address(&[0x72; 20]), "amount": 100, "request_id": "lag-cw-2"}),
    )
    .await;
    assert_eq!(s2, StatusCode::OK, "{b2}");
    let claim2 = b2["id"].as_i64().unwrap();
    let r2 = sender.tick().await.unwrap();
    assert_eq!((r2.batches_created, r2.batches_broadcast), (1, 1));
    assert!(
        lag.served_spent_cells() > served_before_b2,
        "lagging indexer must actually have served batch 1's already-spent cells"
    );
    let inputs2 = batch_input_set(&state, 2).await;
    assert_eq!(
        inputs2,
        HashSet::from([format!("{}:0", hex::encode(&[2u8; 32])), format!("{}:0", hex::encode(&[5u8; 32]))]),
        "batch 2 skips batch 1's in-flight inputs despite the lagging index"
    );
    assert!(inputs1.is_disjoint(&inputs2), "in-flight batches share no inputs");

    // Batch 3: send times out (HTTP 504, node never saw it) -> in-flight
    // `batched`. Its inputs #3 + #6 must also be protected while the index
    // still serves every earlier cell as live.
    gate.timeout_next_send.store(true, Ordering::SeqCst);
    let served_before_b3 = lag.served_spent_cells();
    let (s3, b3) = post_claim_from(
        &app,
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 33)),
        json!({"asset": "cwbtc", "address": LockScript::short_address(&[0x73; 20]), "amount": 100, "request_id": "lag-cw-3"}),
    )
    .await;
    assert_eq!(s3, StatusCode::OK, "{b3}");
    let claim3 = b3["id"].as_i64().unwrap();
    let r3 = sender.tick().await.unwrap();
    assert_eq!((r3.batches_created, r3.batches_broadcast), (1, 0));
    assert_eq!(lag.served_spent_cells() - served_before_b3, 4, "batches 1+2 spent cells still advertised as live");
    let inputs3 = batch_input_set(&state, 3).await;
    assert_eq!(
        inputs3,
        HashSet::from([format!("{}:0", hex::encode(&[3u8; 32])), format!("{}:0", hex::encode(&[6u8; 32]))]),
        "batch 3 uses the last unoccupied token + plain CKB cells"
    );
    assert!(inputs1.is_disjoint(&inputs3) && inputs2.is_disjoint(&inputs3));
    let (tx_hash3, tx_hex3, status3): (String, Vec<u8>, String) =
        sqlx::query_as("SELECT tx_hash, tx_hex, status FROM batches WHERE id = 3")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(status3, "batched", "timed-out batch stays in-flight as batched");

    // All six wallet cells are now occupied by in-flight batches, yet the
    // lagging index STILL advertises all six as live and exposes no change
    // outputs: claim 4 must stay queued without creating a batch or reusing
    // any in-flight input.
    let served_before_b4 = lag.served_spent_cells();
    let (s4, b4) = post_claim_from(
        &app,
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 34)),
        json!({"asset": "cwbtc", "address": LockScript::short_address(&[0x74; 20]), "amount": 100, "request_id": "lag-cw-4"}),
    )
    .await;
    assert_eq!(s4, StatusCode::OK, "{b4}");
    let claim4 = b4["id"].as_i64().unwrap();
    let r4 = sender.tick().await.unwrap();
    assert_eq!(r4.batches_created, 0, "no batch built from occupied in-flight inputs");
    assert_eq!(r4.replays, 0, "batch 3 is still inside the replay backoff");
    assert_eq!(lag.served_spent_cells() - served_before_b4, 4, "lagging index still serves all 6 wallet cells (4 already mempool-spent) as live");
    assert_eq!(gate.sent_params().len(), 3, "no extra send for claim 4");
    assert_eq!(claim_status(&app, claim4).await, "queued");
    let total_occupancies: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM input_occupancies")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(total_occupancies, 6, "every wallet cell occupied at most once");

    // Indexer catches up and batch 3's replay backoff elapses: batch 3
    // replays the exact same persisted bytes/hash (never a rebuilt tx over
    // re-served index cells) and becomes broadcast; claim 4 stays queued.
    lag.active.store(false, Ordering::SeqCst);
    clock.store(T0 + 30, Ordering::SeqCst);
    let r5 = sender.tick().await.unwrap();
    assert_eq!((r5.batches_created, r5.replays, r5.batches_broadcast), (0, 1, 1));
    let sent = gate.sent_params();
    assert_eq!(sent.len(), 4);
    assert_eq!(sent_tx_bytes(&sent[3]), tx_hex3, "batch 3 replay is byte-identical");
    assert_eq!(sent_tx_hash(&sent[3]), tx_hash3);
    assert_eq!(batch_input_set(&state, 3).await, inputs3);

    // Node commits all three batches: claims 1–3 confirm under their
    // original hashes, claim 4 remains queued, and occupancy is untouched.
    gate.committed.store(true, Ordering::SeqCst);
    let r6 = sender.tick().await.unwrap();
    assert_eq!((r6.batches_confirmed, r6.batches_created), (3, 0));
    assert_eq!(gate.sent_params().len(), 4);
    for claim_id in [claim1, claim2, claim3] {
        assert_eq!(claim_status(&app, claim_id).await, "confirmed");
    }
    assert_eq!(claim_status(&app, claim4).await, "queued");
    let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM batches ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert_eq!(statuses, vec!["confirmed", "confirmed", "confirmed"]);
    assert_eq!(batch_input_set(&state, 1).await, inputs1);
    assert_eq!(batch_input_set(&state, 2).await, inputs2);
    assert_eq!(batch_input_set(&state, 3).await, inputs3);

    drop(sender);
    drop(app);
    state.pool.close().await;
    std::fs::remove_file(&db).ok();
    std::fs::remove_dir_all(&dir).ok();
    server.abort();
}

// ---------------------------------------------------------------------------
// cWBTC candidate liveness error classification regression tests
// ---------------------------------------------------------------------------

async fn run_cwbtc_liveness_scenario(interleaved: bool, cell_count: u8) -> (Result<Option<faucet::engine::BuiltTx>, faucet::engine::EngineError>, usize) {
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone)]
    struct CwLivenessStub {
        calls: Arc<AtomicUsize>,
        interleaved: bool,
        cell_count: u8,
    }

    async fn handler(State(stub): State<CwLivenessStub>, Json(req): Json<Value>) -> axum::response::Response {
        let method = req["method"].as_str().unwrap_or("");
        let params = req["params"].as_array().cloned().unwrap_or_default();
        let id = req["id"].clone();
        match method {
            "get_blockchain_info" => Json(json!({"jsonrpc":"2.0","id":id,"result":{
                "chain": "ckb_testnet", "alerts": [], "difficulty": "0x1", "epoch": "0x1",
                "is_initial_block_download": false, "median_time": "0x1"
            }})).into_response(),
            "get_block_hash" => Json(json!({"jsonrpc":"2.0","id":id,"result": faucet::pudge::PUDGE_GENESIS_HASH})).into_response(),
            "get_indexer_tip" => Json(json!({"jsonrpc":"2.0","id":id,"result": {
                "block_hash": format!("0x{}", "11".repeat(32)), "block_number": "0x1000"
            }})).into_response(),
            "get_cells" => {
                let lock_script = params[0]["script"].clone();
                let type_script = serde_json::to_value(ckb_jsonrpc_types::Script::from(cwbtc_type_script())).unwrap();
                let data_hex: String = TOKEN_100.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect();
                let objects: Vec<Value> = (0..stub.cell_count)
                    .map(|i| json!({
                        "block_number": "0x10",
                        "out_point": {"index": "0x0", "tx_hash": format!("0x{}", format!("{:02}", i + 1).repeat(32))},
                        "output": {
                            "capacity": format!("0x{:x}", 200u64 * CKB_SHANNONS),
                            "lock": lock_script,
                            "type": type_script
                        },
                        "output_data": format!("0x{data_hex}"),
                        "tx_index": "0x0"
                    }))
                    .collect();
                Json(json!({"jsonrpc":"2.0","id":id,"result": {"last_cursor": "0x", "objects": objects}})).into_response()
            }
            "get_live_cell" => {
                let n = stub.calls.fetch_add(1, Ordering::SeqCst);
                if stub.interleaved && n % 2 == 0 {
                    Json(json!({"jsonrpc":"2.0","id":id,"error": {"code": -32000, "message": "transient RPC error"}})).into_response()
                } else {
                    Json(json!({"jsonrpc":"2.0","id":id,"result": {"status": "dead", "cell": null}})).into_response()
                }
            }
            _ => Json(json!({"jsonrpc":"2.0","id":id,"error": {"code": -32601, "message": "unexpected"}})).into_response(),
        }
    }

    let stub = CwLivenessStub { calls: Arc::new(AtomicUsize::new(0)), interleaved, cell_count };
    let calls_ref = stub.calls.clone();
    let app = Router::new().route("/", post(handler)).with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });

    let dir = std::env::temp_dir().join(format!("faucet-cw-liveness-{}-{}", std::process::id(), cell_count));
    std::fs::create_dir_all(&dir).unwrap();
    let sk = SecretKey::from_slice(&[0x66; 32]).unwrap();
    let key_path = write_key_file(&dir, "cw.json", &sk);
    let cfg = PudgeConfig {
        rpc: format!("http://{addr}"),
        indexer: format!("http://{addr}"),
        secrets_path: key_path.clone(),
        ..Default::default()
    };
    let engine = tokio::task::spawn_blocking(move || PudgeCwbtcEngine::connect(&cfg, &key_path))
        .await
        .unwrap()
        .unwrap();

    let db = temp_db("cw-liveness");
    let state = Arc::new(FaucetState {
        pool: connect(&db).await.unwrap(),
        now: Arc::new(|| T0),
        quotas: QuotaConfig::default(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: true,
    });

    let res = engine.build_tx(&state, &[cwbtc_claim(1, [0x51; 20])]).await;
    let calls = calls_ref.load(Ordering::SeqCst);

    handle.abort();
    state.pool.close().await;
    for suffix in ["", "-wal", "-shm"] {
        std::fs::remove_file(format!("{db}{suffix}")).ok();
    }
    std::fs::remove_dir_all(&dir).ok();
    (res, calls)
}

#[tokio::test]
async fn cwbtc_interleaved_dead_resets_rpc_streak() {
    let (res, calls) = run_cwbtc_liveness_scenario(true, 7).await;
    assert_eq!(calls, 7, "must scan all 7 candidates when dead cells break RPC error streaks");
    let err = res.unwrap_err();
    assert!(
        err.to_string().contains("all candidate cWBTC wallet cells failed")
            && !err.to_string().contains("consecutive get_live_cell"),
        "expected summary node-unavailable error after full scan, got: {err}"
    );
}

#[tokio::test]
async fn cwbtc_all_dead_cells_with_zero_rpc_errors_stay_queued_not_error() {
    let (res, calls) = run_cwbtc_liveness_scenario(false, 5).await;
    assert_eq!(calls, 5);
    let built = res.expect("all-dead cWBTC cells must be normal insufficiency (Ok(None)), not Err");
    assert!(built.is_none(), "claims remain queued when all token cells are spent");
}
