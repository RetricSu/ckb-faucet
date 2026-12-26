//! Loopback-only stub Pudge JSON-RPC + indexer for offline container/host
//! acceptance of the dual-asset real Pudge mode and the inventory
//! replenishment drill.
//!
//! It serves the pinned Pudge chain name + genesis hash, synthetic CKB and
//! cWBTC hot-wallet live cells, cycle estimation, broadcast and committed
//! status — with NO external network access. A `GET /__stats` endpoint lets
//! the acceptance script assert what the container actually broadcast.
//!
//! Usage:
//!   # 1. Create synthetic 0600 key files outside the repo (never committed):
//!   cargo run --offline --locked --example pudge_stub -- --gen-synthetic-keys /tmp/faucet-keys
//!   # 2. Serve the stub on loopback using the printed hot-wallet addresses:
//!   cargo run --offline --locked --example pudge_stub -- --addr 127.0.0.1:18114 \
//!     --ckb-address ckt1... --cwbtc-address ckt1...
//!
//! Optional drill controls (all default to the original container-acceptance
//! behaviour):
//!   --ckb-cells N --ckb-capacity-ckb N
//!   --cwbtc-token-cells N --cwbtc-token-amount-base N --cwbtc-token-capacity-ckb N
//!   --cwbtc-plain-cells N --cwbtc-plain-capacity-ckb N
//!   --no-auto-confirm                 (sent txs stay `pending` until enabled)
//!   POST /__control {"auto_confirm": bool, "indexer_lag": bool,
//!                    "replenish": {"wallet": "ckb"|"cwbtc",
//!                                   "cells": [{"capacity_ckb": 200, "token_base": 10000000000}]}}
//!
//! Stub fidelity boundary: this stub checks molecule decoding and tracks
//! spent outpoints / same-wallet change outputs, but does NOT execute CKB
//! lock/type scripts or validate xUDT conservation itself (the real engine's
//! `validate_cwbtc_tx` and signature checks cover that in the faucet).

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use ckb_jsonrpc_types as json;
use ckb_sdk::constants::SIGHASH_TYPE_HASH;
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, ScriptHashType},
    packed::{CellOutput, OutPoint, Script, Transaction},
    prelude::*,
    H256,
};
use faucet::pudge::{PUDGE_CHAIN_NAME, PUDGE_GENESIS_HASH};
use faucet::pudge_cwbtc::{cwbtc_type_script, pudge_address_of_lock};
use serde_json::{json, Value};
use std::str::FromStr;

type CellTuple = (OutPoint, CellOutput, Vec<u8>);

struct WalletCells {
    cells: Vec<CellTuple>,
}

struct StubState {
    ckb: Mutex<WalletCells>,
    cwbtc: Mutex<WalletCells>,
    ckb_lock: Script,
    cwbtc_lock: Script,
    auto_confirm: AtomicBool,
    report_rejected: AtomicBool,
    indexer_lag: AtomicBool,
    lag_snapshot: Mutex<Option<Vec<CellTuple>>>,
    next_synth_prefix: Mutex<u8>,
    spent: Mutex<HashSet<String>>,
    pending_change: Mutex<Vec<CellTuple>>,
    sends: Mutex<Vec<Value>>,
    replenishments: Mutex<Vec<Value>>,
    rpc_counts: Mutex<BTreeMap<String, u64>>,
}

fn key_from_seed(seed: u8) -> secp256k1::SecretKey {
    secp256k1::SecretKey::from_slice(&[seed; 32]).expect("valid synthetic key")
}

fn lock_of_seed(seed: u8) -> Script {
    let pk = secp256k1::PublicKey::from_secret_key(&ckb_sdk::SECP256K1, &key_from_seed(seed));
    let h160 = ckb_hash::blake2b_256(&pk.serialize()[..])[..20].to_vec();
    Script::new_builder()
        .code_hash(SIGHASH_TYPE_HASH.pack())
        .hash_type(ScriptHashType::Type)
        .args(Bytes::from(h160).pack())
        .build()
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn outpoint_key(op: &OutPoint) -> String {
    let idx: u32 = op.index().unpack();
    format!("{}:{idx}", hex_encode(op.tx_hash().as_slice()))
}

fn synthetic_cells(
    lock: Script,
    prefix: u8,
    start_index: u32,
    count: u32,
    capacity_ckb: u64,
    token_raw: Option<u128>,
) -> Vec<CellTuple> {
    (0..count)
        .map(|i| {
            let op = OutPoint::new_builder()
                .tx_hash([prefix; 32].pack())
                .index(start_index + i)
                .build();
            let type_script = token_raw.map(|_| cwbtc_type_script());
            let output = CellOutput::new_builder()
                .lock(lock.clone())
                .type_(type_script.pack())
                .capacity(Capacity::shannons(capacity_ckb * 100_000_000).pack())
                .build();
            let data = token_raw
                .map(|v| v.to_le_bytes().to_vec())
                .unwrap_or_default();
            (op, output, data)
        })
        .collect()
}

fn write_synthetic_key(dir: &Path, name: &str, seed: u8) -> std::io::Result<String> {
    let sk = key_from_seed(seed);
    let address = pudge_address_of_lock(&lock_of_seed(seed));
    let path = dir.join(name);
    if !path.exists() {
        let body = json!({
            "private_key": format!("0x{}", hex_encode(&sk.secret_bytes())),
            "address": address,
        });
        std::fs::write(&path, serde_json::to_string_pretty(&body)? + "\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(address)
}

/// Genesis block shape matching ckb-sdk's `DefaultCellDepResolver` layout
/// (sighash system script sits at genesis tx[1] output[1]).
fn stub_genesis_block() -> Value {
    let script =
        json!({"code_hash": format!("0x{}", "00".repeat(32)), "hash_type": "type", "args": "0x"});
    let cell = |t: Value| json!({"capacity": "0x0", "lock": script, "type": t});
    let tx = |outputs: Vec<Value>| {
        json!({
            "hash": format!("0x{}", "55".repeat(32)), "version": "0x0", "cell_deps": [], "header_deps": [],
            "inputs": [{"previous_output": {"tx_hash": format!("0x{}", "00".repeat(32)), "index": "0xffffffff"}, "since": "0x0"}],
            "outputs": outputs,
            "outputs_data": ["0x", "0x"],
            "witnesses": []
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

fn find_cell(
    cells: &[CellTuple],
    spent: &HashSet<String>,
    hash: &str,
    idx: u32,
) -> Option<(CellOutput, Vec<u8>)> {
    cells.iter().find_map(|(op, output, data)| {
        (hex_encode(op.tx_hash().as_slice()) == hash
            && u32::from(op.index()) == idx
            && !spent.contains(&outpoint_key(op)))
        .then(|| (output.clone(), data.clone()))
    })
}

fn cell_to_json(op: &OutPoint, output: &CellOutput, data: &[u8]) -> Value {
    let cap: u64 = output.capacity().unpack();
    let idx: u32 = op.index().unpack();
    let t = output
        .type_()
        .to_opt()
        .map(|s| serde_json::to_value(json::Script::from(s)).unwrap())
        .unwrap_or(Value::Null);
    json!({
        "block_number": "0x10",
        "out_point": {"index": format!("0x{idx:x}"), "tx_hash": format!("0x{}", hex_encode(op.tx_hash().as_slice()))},
        "output": {
            "capacity": format!("0x{cap:x}"),
            "lock": serde_json::to_value(json::Script::from(output.lock())).unwrap(),
            "type": t,
        },
        "output_data": format!("0x{}", hex_encode(data)),
        "tx_index": "0x0"
    })
}

async fn rpc_handler(
    State(state): State<Arc<StubState>>,
    Json(req): Json<Value>,
) -> axum::response::Response {
    let method = req["method"].as_str().unwrap_or("");
    let params = req["params"].as_array().cloned().unwrap_or_default();
    {
        let mut counts = state.rpc_counts.lock().unwrap();
        *counts.entry(method.to_string()).or_insert(0) += 1;
    }
    let result = match method {
        "get_blockchain_info" => json!({
            "chain": PUDGE_CHAIN_NAME, "alerts": [], "difficulty": "0x1", "epoch": "0x1",
            "is_initial_block_download": false, "median_time": "0x1"
        }),
        "get_block_hash" => json!(PUDGE_GENESIS_HASH),
        "get_block_by_number" => stub_genesis_block(),
        "get_indexer_tip" => json!({"block_hash": format!("0x{}", "11".repeat(32)), "block_number": "0x1000"}),
        "get_cells" => {
            let script: Script = match serde_json::from_value::<json::Script>(params[0]["script"].clone()) {
                Ok(s) => s.into(),
                Err(e) => return Json(json!({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32602, "message": e.to_string()}})).into_response(),
            };
            if state.indexer_lag.load(Ordering::SeqCst) {
                // Frozen pre-spend snapshot: keeps serving already-spent cells
                // and hides change outputs / new replenishments until caught up.
                let snap = state.lag_snapshot.lock().unwrap();
                let objects: Vec<Value> = snap.as_ref().into_iter().flatten()
                    .filter(|(_, o, _)| o.lock() == script)
                    .map(|(op, o, d)| cell_to_json(op, o, d))
                    .collect();
                return Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": {"last_cursor": "0x", "objects": objects}})).into_response();
            }
            let spent = state.spent.lock().unwrap();
            let mut objects = Vec::new();
            for wallet in [&state.ckb, &state.cwbtc] {
                for (op, output, data) in &wallet.lock().unwrap().cells {
                    if output.lock() == script && !spent.contains(&outpoint_key(op)) {
                        objects.push(cell_to_json(op, output, data));
                    }
                }
            }
            json!({"last_cursor": "0x", "objects": objects})
        }
        "get_live_cell" => {
            let hash = params[0]["tx_hash"].as_str().unwrap_or("").trim_start_matches("0x");
            let idx = u32::from_str_radix(params[0]["index"].as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(u32::MAX);
            let lagging = state.indexer_lag.load(Ordering::SeqCst);
            let snap = state.lag_snapshot.lock().unwrap();
            let found = if lagging {
                snap.as_ref().and_then(|cells| find_cell(cells, &HashSet::new(), hash, idx))
            } else {
                drop(snap);
                let spent = state.spent.lock().unwrap();
                [&state.ckb, &state.cwbtc].into_iter().find_map(|w| {
                    find_cell(&w.lock().unwrap().cells, &spent, hash, idx)
                })
            };
            match found {
                Some((output, data)) => {
                    let cap: u64 = output.capacity().unpack();
                    json!({
                        "status": "live",
                        "block_hash": format!("0x{}", "22".repeat(32)),
                        "cell": {
                            "output": {
                                "capacity": format!("0x{cap:x}"),
                                "lock": serde_json::to_value(json::Script::from(output.lock())).unwrap(),
                                "type": output.type_().to_opt().map(|s| serde_json::to_value(json::Script::from(s)).unwrap()).unwrap_or(Value::Null),
                            },
                            "data": {"content": format!("0x{}", hex_encode(&data)), "hash": format!("0x{}", "33".repeat(32))}
                        }
                    })
                }
                None => json!({"status": "dead", "cell": null}),
            }
        }
        "estimate_cycles" => json!({"cycles": "0x19639f"}), // 1,663,103 cycles
        "send_transaction" => {
            let parsed = serde_json::from_value::<json::Transaction>(params[0].clone())
                .map(|t| Transaction::from(t).into_view());
            match parsed {
                Ok(view) => {
                    let hash = format!("0x{}", hex_encode(view.hash().as_slice()));
                    let is_cwbtc = view.outputs().into_iter().any(|o| o.type_() == cwbtc_type_script().into());
                    let mut spent = state.spent.lock().unwrap();
                    let mut input_capacity = 0u64;
                    let mut input_token = 0u128;
                    {
                        let ckb_cells = state.ckb.lock().unwrap();
                        let cwbtc_cells = state.cwbtc.lock().unwrap();
                        for input in view.inputs() {
                            let op = input.previous_output();
                            spent.insert(outpoint_key(&op));
                            let h = hex_encode(op.tx_hash().as_slice());
                            let idx: u32 = op.index().unpack();
                            if let Some((out, data)) = find_cell(&ckb_cells.cells, &HashSet::new(), &h, idx)
                                .or_else(|| find_cell(&cwbtc_cells.cells, &HashSet::new(), &h, idx))
                            {
                                let cap: u64 = out.capacity().unpack();
                                input_capacity += cap;
                                if out.type_() == cwbtc_type_script().into() && data.len() == 16 {
                                    input_token += u128::from_le_bytes(data.try_into().unwrap());
                                }
                            }
                        }
                    }
                    let mut output_capacity = 0u64;
                    let mut output_token = 0u128;
                    // Hold pending_change across the auto_confirm check and push
                    // so toggling auto_confirm + draining pending_change (which
                    // happens under this same mutex) is atomic with it.
                    // Lock order everywhere: spent -> pending_change -> ckb/cwbtc.
                    let mut pending_guard = state.pending_change.lock().unwrap();
                    for (idx, (output, data)) in view.outputs().into_iter().zip(view.outputs_data()).enumerate() {
                        let cap: u64 = output.capacity().unpack();
                        output_capacity += cap;
                        if output.type_() == cwbtc_type_script().into() && data.raw_data().len() == 16 {
                            output_token += u128::from_le_bytes(data.raw_data().as_ref().try_into().unwrap());
                        }
                        // Materialize outputs to tracked wallet locks only
                        // once committed (never while pending). Byte-identical
                        // replays (`resend`) have the same tx_hash and output
                        // index: dedupe by outpoint so a replay never credits
                        // the same cell twice (one tx can only commit once).
                        if output.lock() == state.ckb_lock || output.lock() == state.cwbtc_lock {
                            let op = OutPoint::new_builder()
                                .tx_hash(view.hash())
                                .index(idx as u32)
                                .build();
                            let cell = (op, output.clone(), data.raw_data().to_vec());
                            if state.auto_confirm.load(Ordering::SeqCst) {
                                let target = if output.lock() == state.ckb_lock {
                                    &state.ckb
                                } else {
                                    &state.cwbtc
                                };
                                let mut w = target.lock().unwrap();
                                if !w.cells.iter().any(|(existing, _, _)| *existing == cell.0) {
                                    w.cells.push(cell);
                                }
                            } else if !pending_guard.iter().any(|(existing, _, _)| *existing == cell.0) {
                                pending_guard.push(cell);
                            }
                        }
                    }
                    drop(pending_guard);
                    drop(spent);
                    state.sends.lock().unwrap().push(json!({
                        "tx_hash": hash,
                        "tx_hex": format!("0x{}", hex_encode(&view.data().as_bytes())),
                        "kind": if is_cwbtc { "cwbtc" } else { "ckb" },
                        "inputs": view.inputs().len(),
                        "outputs": view.outputs().len(),
                        "bytes": view.data().as_bytes().len(),
                        "input_capacity_shannons": input_capacity,
                        "output_capacity_shannons": output_capacity,
                        "fee_shannons": input_capacity.saturating_sub(output_capacity),
                        "input_token_base": input_token,
                        "output_token_base": output_token,
                    }));
                    json!(hash)
                }
                Err(e) => return Json(json!({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32602, "message": e.to_string()}})).into_response(),
            }
        }
        "get_transaction" => {
            let requested = params[0].as_str().unwrap_or("").trim_start_matches("0x");
            // Hold pending_change while reading auto_confirm so a concurrent
            // auto_confirm=true + drain cannot report Committed before its
            // outputs are materialized. Lock order: pending_change -> sends.
            let _pending_guard = state.pending_change.lock().unwrap();
            let sends = state.sends.lock().unwrap();
            if sends.iter().any(|s| s["tx_hash"].as_str().unwrap_or("").trim_start_matches("0x") == requested) {
                let auto = state.auto_confirm.load(Ordering::SeqCst);
                serde_json::to_value(json::TransactionWithStatusResponse {
                    transaction: None,
                    cycles: None,
                    time_added_to_pool: Some(0x100u64.into()),
                    tx_status: if state.report_rejected.load(Ordering::SeqCst) {
                        json::TxStatus::rejected("synthetic rejection".into())
                    } else if auto {
                        json::TxStatus::committed(0x100u64.into(), H256::from([0x22u8; 32]), 0u32.into())
                    } else {
                        json::TxStatus::pending()
                    },
                    fee: None,
                    min_replace_fee: None,
                })
                .unwrap()
            } else {
                Value::Null
            }
        }
        other => return Json(json!({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": format!("unexpected method {other}")}})).into_response(),
    };
    Json(json!({"jsonrpc": "2.0", "id": req["id"].clone(), "result": result})).into_response()
}

/// Caller MUST hold `state.pending_change` lock and have set `auto_confirm`
/// to true before calling, so `send_transaction` cannot interleave a push.
fn commit_pending_change_locked(state: &StubState, pending: &mut Vec<CellTuple>) {
    for (op, output, data) in pending.drain(..) {
        let target = if output.lock() == state.ckb_lock {
            &state.ckb
        } else {
            &state.cwbtc
        };
        let mut w = target.lock().unwrap();
        if !w.cells.iter().any(|(existing, _, _)| *existing == op) {
            w.cells.push((op, output, data));
        }
    }
}

/// Loopback-only drill control: toggle confirmation/indexer lag or add new
/// inbound cells to one of the two synthetic hot wallets.
async fn control_handler(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    if let Some(v) = body.get("report_rejected").and_then(Value::as_bool) {
        state.report_rejected.store(v, Ordering::SeqCst);
    }
    if let Some(v) = body.get("auto_confirm").and_then(Value::as_bool) {
        let mut pending = state.pending_change.lock().unwrap();
        state.auto_confirm.store(v, Ordering::SeqCst);
        if v {
            commit_pending_change_locked(&state, &mut pending);
        }
        drop(pending);
    }
    if let Some(lag) = body.get("indexer_lag").and_then(Value::as_bool) {
        let mut snap = state.lag_snapshot.lock().unwrap();
        if lag && !state.indexer_lag.swap(true, Ordering::SeqCst) {
            let mut frozen = state.ckb.lock().unwrap().cells.clone();
            frozen.extend(state.cwbtc.lock().unwrap().cells.clone());
            *snap = Some(frozen);
        } else if !lag && state.indexer_lag.swap(false, Ordering::SeqCst) {
            *snap = None;
        }
    }
    if let Some(rep) = body.get("replenish") {
        let wallet = rep["wallet"].as_str().unwrap_or("");
        let Some(specs) = rep["cells"].as_array() else {
            return Json(json!({"error": "replenish.cells must be an array"})).into_response();
        };
        let lock = match wallet {
            "ckb" => state.ckb_lock.clone(),
            "cwbtc" => state.cwbtc_lock.clone(),
            _ => return Json(json!({"error": "wallet must be 'ckb' or 'cwbtc'"})).into_response(),
        };
        let mut prefix_guard = state.next_synth_prefix.lock().unwrap();
        let prefix = *prefix_guard;
        *prefix_guard = prefix_guard.wrapping_add(1);
        let mut added = Vec::new();
        for (i, spec) in specs.iter().enumerate() {
            let cap_ckb = spec["capacity_ckb"].as_u64().unwrap_or(0);
            let token_base = spec["token_base"].as_u64().map(|v| v as u128);
            if cap_ckb == 0 {
                return Json(json!({"error": "capacity_ckb must be > 0"})).into_response();
            }
            let cells = synthetic_cells(lock.clone(), prefix, i as u32, 1, cap_ckb, token_base);
            let op = cells[0].0.clone();
            let target = if wallet == "ckb" {
                &state.ckb
            } else {
                &state.cwbtc
            };
            target
                .lock()
                .unwrap()
                .cells
                .push(cells.into_iter().next().unwrap());
            added.push(json!({
                "out_point": format!("0x{}", outpoint_key(&op)),
                "capacity_shannons": cap_ckb * 100_000_000,
                "token_base": token_base,
            }));
        }
        state.replenishments.lock().unwrap().push(json!({
            "wallet": wallet,
            "cells": added,
        }));
    }
    Json(json!({"ok": true})).into_response()
}

async fn stats_handler(State(state): State<Arc<StubState>>) -> axum::response::Response {
    let sends = state.sends.lock().unwrap().clone();
    let counts = state.rpc_counts.lock().unwrap().clone();
    let spent = state.spent.lock().unwrap().clone();
    let replenishments = state.replenishments.lock().unwrap().clone();
    let ckb_cells = state.ckb.lock().unwrap();
    let cwbtc_cells = state.cwbtc.lock().unwrap();
    let ckb_unspent: Vec<_> = ckb_cells
        .cells
        .iter()
        .filter(|(op, _, _)| !spent.contains(&outpoint_key(op)))
        .collect();
    let cwbtc_unspent: Vec<_> = cwbtc_cells
        .cells
        .iter()
        .filter(|(op, _, _)| !spent.contains(&outpoint_key(op)))
        .collect();
    let unspent_token: u128 = cwbtc_unspent
        .iter()
        .filter(|(_, o, _)| o.type_() == cwbtc_type_script().into())
        .map(|(_, _, d)| {
            if d.len() == 16 {
                u128::from_le_bytes(d.clone().try_into().unwrap())
            } else {
                0
            }
        })
        .sum();
    Json(json!({
        "send_calls": sends.len(),
        "spent_outpoints": spent.len(),
        "transactions": sends,
        "replenishments": replenishments,
        "rpc_calls": counts,
        "wallets": {
            "ckb": {
                "total_cells": ckb_cells.cells.len(),
                "unspent_cells": ckb_unspent.len(),
                "unspent_capacity_shannons": ckb_unspent.iter().map(|(_, o, _)| { let c: u64 = o.capacity().unpack(); c }).sum::<u64>(),
            },
            "cwbtc": {
                "total_cells": cwbtc_cells.cells.len(),
                "unspent_cells": cwbtc_unspent.len(),
                "unspent_token_cells": cwbtc_unspent.iter().filter(|(_, o, _)| o.type_() == cwbtc_type_script().into()).count(),
                "unspent_plain_cells": cwbtc_unspent.iter().filter(|(_, o, _)| o.type_().is_none()).count(),
                "unspent_capacity_shannons": cwbtc_unspent.iter().map(|(_, o, _)| { let c: u64 = o.capacity().unpack(); c }).sum::<u64>(),
                "unspent_token_base": unspent_token,
            }
        }
    }))
    .into_response()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut addr = "127.0.0.1:18114".parse::<SocketAddr>()?;
    let mut gen_dir: Option<PathBuf> = None;
    let mut ckb_address: Option<String> = None;
    let mut cwbtc_address: Option<String> = None;
    let mut allow_non_loopback = false;
    let mut ckb_count = 8u32;
    let mut ckb_capacity = 500_000u64;
    let mut cwbtc_token_count = 8u32;
    let mut cwbtc_token_amount = 100u128 * 100_000_000;
    let mut cwbtc_token_capacity = 200u64;
    let mut cwbtc_plain_count = 8u32;
    let mut cwbtc_plain_capacity = 10_000u64;
    let mut auto_confirm = true;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--addr" => addr = args.next().ok_or("--addr needs a value")?.parse()?,
            "--gen-synthetic-keys" => {
                gen_dir = Some(PathBuf::from(
                    args.next().ok_or("--gen-synthetic-keys needs a dir")?,
                ))
            }
            "--ckb-address" => {
                ckb_address = Some(args.next().ok_or("--ckb-address needs a value")?)
            }
            "--cwbtc-address" => {
                cwbtc_address = Some(args.next().ok_or("--cwbtc-address needs a value")?)
            }
            "--ckb-cells" => ckb_count = args.next().ok_or("--ckb-cells needs a value")?.parse()?,
            "--ckb-capacity-ckb" => {
                ckb_capacity = args
                    .next()
                    .ok_or("--ckb-capacity-ckb needs a value")?
                    .parse()?
            }
            "--cwbtc-token-cells" => {
                cwbtc_token_count = args
                    .next()
                    .ok_or("--cwbtc-token-cells needs a value")?
                    .parse()?
            }
            "--cwbtc-token-amount-base" => {
                cwbtc_token_amount = args
                    .next()
                    .ok_or("--cwbtc-token-amount-base needs a value")?
                    .parse()?
            }
            "--cwbtc-token-capacity-ckb" => {
                cwbtc_token_capacity = args
                    .next()
                    .ok_or("--cwbtc-token-capacity-ckb needs a value")?
                    .parse()?
            }
            "--cwbtc-plain-cells" => {
                cwbtc_plain_count = args
                    .next()
                    .ok_or("--cwbtc-plain-cells needs a value")?
                    .parse()?
            }
            "--cwbtc-plain-capacity-ckb" => {
                cwbtc_plain_capacity = args
                    .next()
                    .ok_or("--cwbtc-plain-capacity-ckb needs a value")?
                    .parse()?
            }
            "--no-auto-confirm" => auto_confirm = false,
            "--allow-non-loopback" => allow_non_loopback = true,
            "--help" | "-h" => {
                println!("Usage: pudge_stub [--addr 127.0.0.1:18114] [--gen-synthetic-keys DIR]\n\
                          \x20          [--ckb-address CKT1] [--cwbtc-address CKT1] [--allow-non-loopback]\n\
                          \x20          [--ckb-cells N] [--ckb-capacity-ckb N]\n\
                          \x20          [--cwbtc-token-cells N] [--cwbtc-token-amount-base N] [--cwbtc-token-capacity-ckb N]\n\
                          \x20          [--cwbtc-plain-cells N] [--cwbtc-plain-capacity-ckb N] [--no-auto-confirm]");
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}").into()),
        }
    }

    if let Some(dir) = gen_dir {
        std::fs::create_dir_all(&dir)?;
        let ckb = write_synthetic_key(&dir, "ckb-hot.json", 0x41)?;
        let cwbtc = write_synthetic_key(&dir, "cwbtc-hot.json", 0x42)?;
        println!("{ckb}\n{cwbtc}");
        return Ok(());
    }

    if !addr.ip().is_loopback() && !allow_non_loopback {
        return Err(format!("refusing non-loopback stub bind {addr} (pass --allow-non-loopback for a private test bridge)").into());
    }
    let ckb_addr = ckb_address.unwrap_or_else(|| pudge_address_of_lock(&lock_of_seed(0x41)));
    let cwbtc_addr = cwbtc_address.unwrap_or_else(|| pudge_address_of_lock(&lock_of_seed(0x42)));
    let parse_lock = |s: &str| -> Result<Script, Box<dyn std::error::Error>> {
        Ok((&ckb_sdk::Address::from_str(s)?).into())
    };
    let ckb_lock = parse_lock(&ckb_addr)?;
    let cwbtc_lock = parse_lock(&cwbtc_addr)?;
    if ckb_lock == cwbtc_lock {
        return Err("CKB and cWBTC stub wallets must differ".into());
    }

    let mut cwbtc_cells = synthetic_cells(
        cwbtc_lock.clone(),
        0xbb,
        0,
        cwbtc_token_count,
        cwbtc_token_capacity,
        Some(cwbtc_token_amount),
    );
    cwbtc_cells.extend(synthetic_cells(
        cwbtc_lock.clone(),
        0xcc,
        0,
        cwbtc_plain_count,
        cwbtc_plain_capacity,
        None,
    ));

    let state = Arc::new(StubState {
        ckb: Mutex::new(WalletCells {
            cells: synthetic_cells(ckb_lock.clone(), 0xaa, 0, ckb_count, ckb_capacity, None),
        }),
        cwbtc: Mutex::new(WalletCells { cells: cwbtc_cells }),
        ckb_lock,
        cwbtc_lock,
        auto_confirm: AtomicBool::new(auto_confirm),
        report_rejected: AtomicBool::new(false),
        indexer_lag: AtomicBool::new(false),
        lag_snapshot: Mutex::new(None),
        next_synth_prefix: Mutex::new(0xdd),
        spent: Mutex::new(HashSet::new()),
        pending_change: Mutex::new(Vec::new()),
        sends: Mutex::new(Vec::new()),
        replenishments: Mutex::new(Vec::new()),
        rpc_counts: Mutex::new(BTreeMap::new()),
    });

    let app = Router::new()
        .route("/", post(rpc_handler))
        .route("/__control", post(control_handler))
        .route("/__stats", get(stats_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    eprintln!("stub Pudge RPC + indexer listening on http://{addr} (loopback synthetic only)");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
