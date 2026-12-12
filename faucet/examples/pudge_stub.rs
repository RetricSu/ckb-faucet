//! Loopback-only stub Pudge JSON-RPC + indexer for offline container/host
//! acceptance of the dual-asset real Pudge mode.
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

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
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

struct WalletCells {
    cells: Vec<(OutPoint, CellOutput, Vec<u8>)>,
}

struct StubState {
    ckb: WalletCells,
    cwbtc: WalletCells,
    spent: Mutex<HashSet<String>>,
    sends: Mutex<Vec<Value>>,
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

fn synthetic_cells(lock: Script, prefix: u8, count: u32, capacity_ckb: u64, token_raw: Option<u128>) -> Vec<(OutPoint, CellOutput, Vec<u8>)> {
    (0..count)
        .map(|i| {
            let op = OutPoint::new_builder()
                .tx_hash([prefix; 32].pack())
                .index(i)
                .build();
            let type_script = token_raw.map(|_| cwbtc_type_script());
            let output = CellOutput::new_builder()
                .lock(lock.clone())
                .type_(type_script.pack())
                .capacity(Capacity::shannons(capacity_ckb * 100_000_000).pack())
                .build();
            let data = token_raw.map(|v| v.to_le_bytes().to_vec()).unwrap_or_default();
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
    let script = json!({"code_hash": format!("0x{}", "00".repeat(32)), "hash_type": "type", "args": "0x"});
    let cell = |t: Value| json!({"capacity": "0x0", "lock": script, "type": t});
    let tx = |outputs: Vec<Value>| json!({
        "hash": format!("0x{}", "55".repeat(32)), "version": "0x0", "cell_deps": [], "header_deps": [],
        "inputs": [{"previous_output": {"tx_hash": format!("0x{}", "00".repeat(32)), "index": "0xffffffff"}, "since": "0x0"}],
        "outputs": outputs,
        "outputs_data": ["0x", "0x"],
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

fn find_cell(state: &StubState, hash: &str, idx: u32) -> Option<(CellOutput, Vec<u8>)> {
    let spent = state.spent.lock().unwrap();
    for wallet in [&state.ckb, &state.cwbtc] {
        for (op, output, data) in &wallet.cells {
            if hex_encode(op.tx_hash().as_slice()) == hash
                && u32::from(op.index()) == idx
                && !spent.contains(&outpoint_key(op))
            {
                return Some((output.clone(), data.clone()));
            }
        }
    }
    None
}

async fn rpc_handler(State(state): State<Arc<StubState>>, Json(req): Json<Value>) -> axum::response::Response {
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
            let spent = state.spent.lock().unwrap();
            let objects: Vec<Value> = [&state.ckb, &state.cwbtc]
                .into_iter()
                .flat_map(|w| w.cells.iter())
                .filter(|(op, output, _)| output.lock() == script && !spent.contains(&outpoint_key(op)))
                .map(|(op, output, data)| {
                    let cap: u64 = output.capacity().unpack();
                    let idx: u32 = op.index().unpack();
                    let t = output.type_().to_opt()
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
                })
                .collect();
            json!({"last_cursor": "0x", "objects": objects})
        }
        "get_live_cell" => {
            let hash = params[0]["tx_hash"].as_str().unwrap_or("").trim_start_matches("0x");
            let idx = u32::from_str_radix(params[0]["index"].as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(u32::MAX);
            match find_cell(&state, hash, idx) {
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
                    for input in view.inputs() {
                        spent.insert(outpoint_key(&input.previous_output()));
                    }
                    drop(spent);
                    state.sends.lock().unwrap().push(json!({
                        "tx_hash": hash,
                        "kind": if is_cwbtc { "cwbtc" } else { "ckb" },
                        "inputs": view.inputs().len(),
                        "outputs": view.outputs().len(),
                        "bytes": view.data().as_bytes().len(),
                    }));
                    json!(hash)
                }
                Err(e) => return Json(json!({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32602, "message": e.to_string()}})).into_response(),
            }
        }
        "get_transaction" => {
            let requested = params[0].as_str().unwrap_or("").trim_start_matches("0x");
            let sends = state.sends.lock().unwrap();
            if sends.iter().any(|s| s["tx_hash"].as_str().unwrap_or("").trim_start_matches("0x") == requested) {
                serde_json::to_value(json::TransactionWithStatusResponse {
                    transaction: None,
                    cycles: None,
                    time_added_to_pool: Some(0x100u64.into()),
                    tx_status: json::TxStatus::committed(0x100u64.into(), H256::from([0x22u8; 32]), 0u32.into()),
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

async fn stats_handler(State(state): State<Arc<StubState>>) -> axum::response::Response {
    let sends = state.sends.lock().unwrap().clone();
    let counts = state.rpc_counts.lock().unwrap().clone();
    let spent = state.spent.lock().unwrap().len();
    Json(json!({
        "send_calls": sends.len(),
        "spent_outpoints": spent,
        "transactions": sends,
        "rpc_calls": counts,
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
    while let Some(a) = args.next() {
        match a.as_str() {
            "--addr" => addr = args.next().ok_or("--addr needs a value")?.parse()?,
            "--gen-synthetic-keys" => gen_dir = Some(PathBuf::from(args.next().ok_or("--gen-synthetic-keys needs a dir")?)),
            "--ckb-address" => ckb_address = Some(args.next().ok_or("--ckb-address needs a value")?),
            "--cwbtc-address" => cwbtc_address = Some(args.next().ok_or("--cwbtc-address needs a value")?),
            "--allow-non-loopback" => allow_non_loopback = true,
            "--help" | "-h" => {
                println!("Usage: pudge_stub [--addr 127.0.0.1:18114] [--gen-synthetic-keys DIR]\n       [--ckb-address CKT1] [--cwbtc-address CKT1] [--allow-non-loopback]");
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

    let state = Arc::new(StubState {
        ckb: WalletCells {
            cells: synthetic_cells(lock_of_seed(0x41), 0xaa, 8, 500_000, None),
        },
        cwbtc: WalletCells {
            cells: {
                let mut v = synthetic_cells(lock_of_seed(0x42), 0xbb, 8, 200, Some(100 * 100_000_000));
                v.extend(synthetic_cells(lock_of_seed(0x42), 0xcc, 8, 10_000, None));
                v
            },
        },
        spent: Mutex::new(HashSet::new()),
        sends: Mutex::new(Vec::new()),
        rpc_counts: Mutex::new(BTreeMap::new()),
    });

    let app = Router::new()
        .route("/", post(rpc_handler))
        .route("/__stats", get(stats_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    eprintln!("stub Pudge RPC + indexer listening on http://{addr} (loopback synthetic only)");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}
