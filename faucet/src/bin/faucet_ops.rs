//! faucet-ops: read-only-first maintenance CLI for the Pudge faucet hot
//! wallets (docs/pudge-online-load-test-plan.md §2.6 / §3).
//!
//! Commands:
//! - `cells`: read-only wallet inventory (native CKB or cWBTC view).
//! - `split`: split one confirmed CKB cell into N independent outputs back
//!   to the same wallet (1 tx, 1 fee) so the sender can broadcast
//!   back-to-back batches without waiting for change confirmations.
//! - `sweep`: recover test funds; spend every confirmed, unoccupied cell of
//!   a task-owned test recipient wallet in ONE transaction whose outputs all
//!   go to the destination (online hot wallet), with token and capacity
//!   conservation and no change left behind.
//! - `status` / `resend`: track or replay a persisted transaction by tag.
//!
//! Safety model (mirrors verify/ + faucet sender discipline):
//!   * Pudge gate on every run (chain name + pinned genesis hash).
//!   * Default is dry-run: plan is printed, nothing is persisted or sent;
//!     `--send` persists the signed tx + inputs atomically BEFORE broadcast.
//!   * Local fee: size with placeholder witnesses + cycle budget ->
//!     weight fee taken from the LAST output (change side), capped at
//!     `--max-fee-ckb` (default 0.01 CKB); outputs below 61/146 CKB refuse.
//!   * Tags are immutable: an existing evidence file is never overwritten;
//!     unclear responses are handled by `status`/`resend`, never by rebuild.
//!   * Optional read-only `--db <faucet.db>` excludes all reserved inputs
//!     recorded in `input_occupancies`.
//!   * Private keys never appear in logs, errors or evidence files.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand, ValueEnum};
use ckb_jsonrpc_types as json;
use ckb_sdk::{
    constants::SIGHASH_TYPE_HASH,
    rpc::{
        ckb_indexer::{Order, ScriptType, SearchKey, SearchMode},
        CkbRpcClient, IndexerRpcClient,
    },
    traits::DefaultCellDepResolver,
    ScriptId,
};
use ckb_types::{
    bytes::Bytes,
    core::{BlockView, Capacity, ScriptHashType, TransactionBuilder, TransactionView},
    packed::{Byte32, CellDep, CellInput, CellOutput, OutPoint, Script, WitnessArgs},
    prelude::*,
    H256,
};
use faucet::address::parse_pudge_address;
use faucet::pudge::{
    self, hex_encode, outpoint_id, PudgeSecrets, CKB_SHANNONS, FEE_MARGIN_SHANNONS,
    MIN_OCCUPIED_CAPACITY,
};
use faucet::pudge_cwbtc::{cwbtc_cell_dep, cwbtc_type_script, token_amount};
use serde::{Deserialize, Serialize};

/// Local fee floor for a single sighash group with optional cWBTC transfer.
/// This is a budget, not a VM measurement. Never submit signed drafts to RPC.
const CYCLE_BUDGET: u64 = 10_000_000;
/// Preliminary capacity check. The final fee is checked again after sizing.
const PROVISIONAL_FEE_SHANNONS: u64 = 600;
/// cWBTC token-change minimum occupied capacity.
const CWBTC_MIN_TOKEN_CHANGE: u64 = 146 * CKB_SHANNONS;

#[derive(Parser)]
#[command(
    name = "faucet-ops",
    about = "Pudge faucet hot-wallet maintenance CLI: split UTXOs / sweep test funds (dry-run by default)",
    version
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,

    /// CKB node RPC (Pudge testnet only; genesis hash is pinned and checked).
    #[arg(long, global = true, env = "FAUCET_PUDGE_RPC", default_value = "https://testnet.ckb.dev")]
    rpc: String,
    /// CKB indexer RPC.
    #[arg(long, global = true, env = "FAUCET_PUDGE_INDEXER", default_value = "https://testnet.ckb.dev/indexer")]
    indexer: String,
    /// Required confirmations before an input may be spent.
    #[arg(long, global = true, default_value_t = 4)]
    min_confirmations: u64,
    /// Read-only faucet SQLite. Exclude all reservations, including rejected batches.
    #[arg(long, global = true, env = "FAUCET_OPS_DB")]
    db: Option<PathBuf>,
    /// Confirm the sender is paused and drained (required for --send and resend).
    #[arg(long, global = true)]
    sender_paused_ack: bool,
    /// Cached sighash cell dep JSON (skips the ~2.3MB genesis fetch).
    #[arg(long, global = true)]
    cell_dep_file: Option<PathBuf>,
    /// Evidence directory for signed transactions (created on demand).
    #[arg(long, global = true, env = "FAUCET_OPS_EVIDENCE_DIR", default_value = "faucet-ops-evidence")]
    evidence_dir: PathBuf,
}

#[derive(Subcommand)]
enum Cmd {
    /// Read-only wallet inventory.
    Cells {
        /// 0600 JSON key file of the wallet to inspect.
        #[arg(long)]
        secrets: PathBuf,
        /// Asset view: native CKB cells, or cWBTC token + plain cells.
        #[arg(long, value_enum, default_value_t = AssetArg::Ckb)]
        asset: AssetArg,
    },
    /// Split one confirmed CKB cell into N outputs back to the same wallet.
    Split {
        #[arg(long)]
        secrets: PathBuf,
        /// Immutable evidence tag (refuses to overwrite an existing one).
        #[arg(long)]
        tag: String,
        /// Input outpoint, format <tx_hash>:<index>.
        #[arg(long)]
        input: String,
        /// Output capacities in CKB, comma-separated (each >= 61 CKB).
        #[arg(long, value_delimiter = ',')]
        outputs: Vec<String>,
        /// Hard cap on the tx fee (CKB).
        #[arg(long, default_value = "0.01")]
        max_fee_ckb: String,
        /// Persist the signed tx and broadcast it. Without this flag: dry-run.
        #[arg(long)]
        send: bool,
    },
    /// Sweep every confirmed cell of a test wallet into one tx to `--to`.
    Sweep {
        /// 0600 JSON key file of the (test recipient) wallet to empty.
        #[arg(long)]
        secrets: PathBuf,
        /// Destination Pudge address (e.g. the online hot wallet), or a 0600
        /// JSON key file whose address is used.
        #[arg(long)]
        to: String,
        #[arg(long, value_enum)]
        asset: AssetArg,
        #[arg(long)]
        tag: String,
        #[arg(long, default_value = "0.01")]
        max_fee_ckb: String,
        #[arg(long)]
        send: bool,
    },
    /// Query a persisted transaction by tag (optionally wait for commitment).
    Status {
        #[arg(long)]
        tag: String,
        /// Seconds to wait for commitment (0 = single query).
        #[arg(long, default_value_t = 0)]
        wait: u64,
    },
    /// Replay the exact persisted bytes of a tag (unclear-response recovery).
    Resend {
        #[arg(long)]
        tag: String,
    },
    /// Clear a tag's inputs from the CLI pending registry after a human has
    /// reviewed the on-chain outcome (rejected / double-spent / abandoned).
    Release {
        #[arg(long)]
        tag: String,
        /// Required explicit confirmation: the tag's inputs become spendable
        /// by new faucet-ops transactions again.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum AssetArg {
    Ckb,
    Cwbtc,
}

impl AssetArg {
    fn as_str(&self) -> &'static str {
        match self {
            AssetArg::Ckb => "ckb",
            AssetArg::Cwbtc => "cwbtc",
        }
    }
}

// ---------------------------------------------------------------------------
// Chain data types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RawCell {
    outpoint: OutPoint,
    block_number: u64,
    capacity: u64,
    type_: Option<Script>,
    data: Bytes,
}

impl RawCell {
    fn id(&self) -> String {
        outpoint_id(&self.outpoint)
    }
    fn is_plain_ckb(&self) -> bool {
        self.type_.is_none() && self.data.is_empty()
    }
    fn token_base(&self) -> Option<u128> {
        if self.type_.is_some() && self.data.len() == 16 {
            token_amount(&self.data).ok()
        } else {
            None
        }
    }
    fn is_cwbtc_token(&self) -> bool {
        let t = match &self.type_ {
            Some(t) => t,
            None => return false,
        };
        let expected = cwbtc_type_script();
        t.code_hash() == expected.code_hash()
            && t.hash_type() == expected.hash_type()
            && t.args() == expected.args()
            && self.data.len() == 16
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EvidenceCell {
    outpoint: Option<String>,
    capacity_shannons: u64,
    token_base: Option<u128>,
    lock: String, // "self" | "destination"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TxEvidence {
    tag: String,
    kind: String,
    asset: String,
    network: String,
    rpc: String,
    wallet_address: String,
    destination_address: Option<String>,
    inputs: Vec<EvidenceCell>,
    outputs: Vec<EvidenceCell>,
    fee_shannons: u64,
    tx_hash: String,
    tx_hex: String,
    created_at_unix: i64,
    sent: bool,
    sent_at_unix: Option<i64>,
    last_status: Option<String>,
}

// ---------------------------------------------------------------------------
// Pure planning (unit-tested): capacities, conservation, minima. The final
// exact fee is deducted from the LAST output at assemble time; planners only
// do early provisional-fee feasibility checks.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct PlannedOutput {
    capacity: u64,
    token_base: Option<u128>,
    destination: bool,
}

/// Plan a split: one plain input cell -> N specified outputs (shannons)
/// plus a trailing change output back to self (capacity filled at assemble
/// time with `input - Σoutputs - fee`; the fee is always taken from the
/// change side so the specified amounts stay exact). Early feasibility check
/// uses the provisional fee.
fn plan_split(input_capacity: u64, specs_shannons: &[u64]) -> Result<Vec<PlannedOutput>, String> {
    if specs_shannons.len() < 2 {
        return Err("拆分至少需要两个输出".into());
    }
    let mut outs: Vec<PlannedOutput> = Vec::new();
    let mut sum: u64 = 0;
    for (i, cap) in specs_shannons.iter().enumerate() {
        if *cap < MIN_OCCUPIED_CAPACITY {
            return Err(format!("输出 {} 低于最低容量 61 CKB", i + 1));
        }
        sum = sum.checked_add(*cap).ok_or("输出之和溢出")?;
        outs.push(PlannedOutput { capacity: *cap, token_base: None, destination: false });
    }
    let change = input_capacity
        .checked_sub(sum.checked_add(PROVISIONAL_FEE_SHANNONS).ok_or("容量计算溢出")?)
        .ok_or("输入容量不足以支付全部输出 + 手续费")?;
    if change < MIN_OCCUPIED_CAPACITY {
        return Err(format!(
            "找零 {} shannons 低于最低容量 {}（含预置手续费）",
            change, MIN_OCCUPIED_CAPACITY
        ));
    }
    // Change marker: assemble fills its capacity and deducts the exact fee.
    outs.push(PlannedOutput { capacity: 0, token_base: None, destination: false });
    Ok(outs)
}

/// Plan a native-CKB sweep: a single destination output whose capacity is
/// filled at assemble time with `Σinputs - fee`.
fn plan_sweep_ckb() -> PlannedOutput {
    PlannedOutput { capacity: 0, token_base: None, destination: true }
}

/// Plan a cWBTC sweep: token output carries the full token input capacity;
/// when plain inputs can fund the fee while keeping a 61 CKB change output
/// they form the trailing plain change (the fee side). Plain inputs too small
/// for their own change output (e.g. exactly 61 CKB) are folded INTO the
/// token output instead of aborting a recovery that is perfectly doable.
fn plan_sweep_cwbtc(token_cells: &[RawCell], plain_cells: &[RawCell]) -> Result<Vec<PlannedOutput>, String> {
    let token_total: u128 = token_cells.iter().filter_map(|c| c.token_base()).sum();
    if token_total == 0 {
        return Err("没有可收回的 cWBTC 代币（代币余额为 0）".into());
    }
    let token_cap: u64 = token_cells.iter().map(|c| c.capacity).sum();
    let plain_cap: u64 = plain_cells.iter().map(|c| c.capacity).sum();
    if token_cap + plain_cap < CWBTC_MIN_TOKEN_CHANGE + PROVISIONAL_FEE_SHANNONS {
        return Err("输入总容量不足以支付手续费并保留 146 CKB 代币输出最小占用".into());
    }
    let plain_can_pay_change = plain_cap >= MIN_OCCUPIED_CAPACITY + PROVISIONAL_FEE_SHANNONS;
    if plain_cap > 0 && plain_can_pay_change {
        // Two outputs: token output keeps its capacity; plain change pays the fee.
        Ok(vec![
            PlannedOutput { capacity: token_cap, token_base: Some(token_total), destination: true },
            PlannedOutput { capacity: plain_cap, token_base: None, destination: true },
        ])
    } else {
        // Single token output absorbing the fee (also folds in tiny plain inputs).
        Ok(vec![PlannedOutput {
            capacity: token_cap + plain_cap,
            token_base: Some(token_total),
            destination: true,
        }])
    }
}

/// Post-build invariants for a cWBTC sweep: token and capacity conservation
/// (capacity difference equals the final fee). Minimum occupied capacities
/// are enforced separately in `finalize` against the ACTUAL output lock/type
/// (arbitrary destination locks may need more than the 61/146 CKB constants).
fn validate_sweep_cwbtc(inputs: &[RawCell], outputs: &[PlannedOutput], fee: u64) -> Result<(), String> {
    let in_tok: u128 = inputs.iter().filter_map(|c| c.token_base()).sum();
    let out_tok: u128 = outputs.iter().filter_map(|o| o.token_base).sum();
    if in_tok != out_tok {
        return Err(format!("代币不守恒: 输入 {in_tok} != 输出 {out_tok}"));
    }
    let in_cap: u64 = inputs.iter().map(|c| c.capacity).sum();
    let out_cap: u64 = outputs.iter().map(|o| o.capacity).sum();
    if in_cap != out_cap + fee {
        return Err(format!("容量不守恒: 输入 {in_cap} != 输出 {out_cap} + 手续费 {fee}"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Chain access
// ---------------------------------------------------------------------------

fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

fn parse_ckb(s: &str) -> Result<u64, String> {
    let ckbs: f64 = s.trim().parse().map_err(|_| format!("无效 CKB 金额: {s}"))?;
    if ckbs <= 0.0 || ckbs > 100_000_000.0 {
        return Err(format!("CKB 金额超出范围: {s}"));
    }
    Ok((ckbs * CKB_SHANNONS as f64).round() as u64)
}

fn parse_outpoint(s: &str) -> Result<OutPoint, String> {
    let (hash, idx) = s
        .split_once(':')
        .ok_or_else(|| format!("outpoint 格式应为 <tx_hash>:<index>, 收到 {s}"))?;
    let hash_bytes = hex::decode(hash.trim_start_matches("0x"))
        .map_err(|_| format!("tx_hash 不是合法 hex: {hash}"))?;
    let hash32: [u8; 32] = hash_bytes
        .try_into()
        .map_err(|_| format!("tx_hash 长度不是 32 字节: {hash}"))?;
    let index: u32 = idx.parse().map_err(|_| format!("index 不是整数: {idx}"))?;
    Ok(OutPoint::new_builder()
        .tx_hash(Byte32::from_slice(&hash32).map_err(|e| e.to_string())?)
        .index(index)
        .build())
}

fn indexer_tip(indexer: &IndexerRpcClient) -> Result<u64, String> {
    indexer
        .get_indexer_tip()
        .map_err(|e| format!("get_indexer_tip: {e}"))?
        .map(|t| u64::from(t.block_number))
        .ok_or_else(|| "indexer tip unavailable".to_string())
}

fn collect_cells(indexer: &IndexerRpcClient, lock: &Script, with_data: bool) -> Result<Vec<RawCell>, String> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut after: Option<json::JsonBytes> = None;
    loop {
        let key = SearchKey {
            script: json::Script::from(lock.clone()),
            script_type: ScriptType::Lock,
            script_search_mode: Some(SearchMode::Exact),
            filter: None,
            with_data: Some(with_data),
            group_by_transaction: None,
        };
        let page = indexer
            .get_cells(key, Order::Asc, 100.into(), after.clone())
            .map_err(|e| format!("get_cells: {e}"))?;
        for c in &page.objects {
            let data = c
                .output_data
                .as_ref()
                .map(|d| d.as_bytes().to_vec())
                .unwrap_or_default();
            let cell = RawCell {
                outpoint: OutPoint::new_builder()
                    .tx_hash(c.out_point.tx_hash.pack())
                    .index(c.out_point.index.value())
                    .build(),
                block_number: c.block_number.into(),
                capacity: c.output.capacity.into(),
                type_: c.output.type_.clone().map(Script::from),
                data: Bytes::from(data),
            };
            // Defensive dedupe: an inconsistent indexer/rebroadcast must never
            // make the same outpoint appear twice in one transaction.
            if seen.insert(cell.id()) {
                out.push(cell);
            }
        }
        if page.objects.is_empty() || page.last_cursor.as_bytes().is_empty() {
            break;
        }
        if after.as_ref() == Some(&page.last_cursor) {
            break;
        }
        after = Some(page.last_cursor);
    }
    Ok(out)
}

/// Strict node-side verification of one candidate input: the node MUST return
/// the cell as live, and its lock/capacity/type/data MUST match what the
/// indexer reported. A lagging or inconsistent indexer must never feed wrong
/// capacities into tx construction (the on-chain fee would silently become
/// displayed fee + capacity difference, defeating the --max-fee-ckb cap).
/// Any RPC error or mismatch is an error: spending paths fail closed instead
/// of downgrading a sweep to a silent partial recovery.
fn verify_input_node(client: &CkbRpcClient, cell: &RawCell, wallet_lock: &Script) -> Result<(), String> {
    let resp = client
        .get_live_cell(json::OutPoint::from(cell.outpoint.clone()), true)
        .map_err(|e| format!("get_live_cell {}: {e}", cell.id()))?;
    if resp.status != "live" {
        return Err(format!("节点复核 {} 状态为 {}（非 live）", cell.id(), resp.status));
    }
    let info = resp
        .cell
        .ok_or_else(|| format!("节点复核 {} 缺少 cell 信息", cell.id()))?;
    let out = CellOutput::from(info.output);
    if out.lock() != *wallet_lock {
        return Err(format!("节点复核 {} lock 与钱包不符", cell.id()));
    }
    let cap: u64 = out.capacity().unpack();
    if cap != cell.capacity {
        return Err(format!(
            "节点复核 {} 容量不符: 节点 {} vs 索引器 {} shannons（索引可能滞后/不一致，已中止）",
            cell.id(), cap, cell.capacity
        ));
    }
    if out.type_() != cell.type_.clone().into() {
        return Err(format!("节点复核 {} type script 与索引器不符", cell.id()));
    }
    let data = info
        .data
        .map(|d| d.content.as_bytes().to_vec())
        .unwrap_or_default();
    if data.as_slice() != cell.data.as_ref() {
        return Err(format!("节点复核 {} output_data 与索引器不符", cell.id()));
    }
    Ok(())
}

/// Read every reservation. An unreadable DB must fail closed.
fn occupied_from_db(db: &Path) -> Result<HashSet<String>, String> {
    use sqlx::Connection;
    let rt = tokio::runtime::Runtime::new().map_err(|e| format!("tokio runtime: {e}"))?;
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db)
        .read_only(true)
        .create_if_missing(false);
    let rows: Vec<(Vec<u8>, i64)> = rt.block_on(async {
        let mut conn = sqlx::SqliteConnection::connect_with(&opts)
            .await
            .map_err(|e| format!("read-only open {}: {e}", db.display()))?;
        // Match the sender: even a rejected batch stays reserved until manual release.
        sqlx::query_as("SELECT tx_hash, output_index FROM input_occupancies")
        .fetch_all(&mut conn)
        .await
        .map_err(|e| format!("query input_occupancies: {e}"))
    })?;
    Ok(rows
        .into_iter()
        .map(|(h, i)| format!("{}:{i}", hex_encode(&h)))
        .collect())
}

fn sighash_cell_dep(client: &CkbRpcClient, cache: Option<&Path>) -> Result<CellDep, String> {
    if let Some(path) = cache {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("read cell dep cache {}: {e}", path.display()))?;
        let dep: json::CellDep = serde_json::from_str(&text)
            .map_err(|e| format!("parse cell dep cache: {e}"))?;
        return Ok(CellDep::from(dep));
    }
    let genesis_json = client
        .get_block_by_number(0.into())
        .map_err(|e| format!("get genesis block: {e}"))?
        .ok_or_else(|| "genesis block unavailable".to_string())?;
    let genesis = BlockView::from(genesis_json);
    let resolver = DefaultCellDepResolver::from_genesis(&genesis)
        .map_err(|e| format!("resolve system scripts: {e}"))?;
    let script_id = ScriptId::new_type(SIGHASH_TYPE_HASH);
    let (dep, _name) = resolver
        .get(&script_id)
        .ok_or_else(|| "sighash cell dep missing from genesis".to_string())?;
    Ok(dep.clone())
}

// ---------------------------------------------------------------------------
// Transaction build (two-phase fee, mirrors the service engine)
// ---------------------------------------------------------------------------

/// Build the unsigned transaction. `planned` lists all outputs except the
/// fee: the LAST planned output is reduced by `fee` at build time (the
/// change side), matching the service's `assemble(fee)` semantics.
fn assemble(
    inputs: &[RawCell],
    planned: &[PlannedOutput],
    self_lock: &Script,
    dest_lock: &Script,
    cwbtc: bool,
    sighash_dep: &CellDep,
    fee: u64,
) -> Result<TransactionView, String> {
    let total_in: u64 = inputs.iter().map(|c| c.capacity).sum();
    let head_sum: u64 = planned[..planned.len() - 1]
        .iter()
        .map(|p| p.capacity)
        .sum();
    let last_cap = total_in
        .checked_sub(head_sum.checked_add(fee).ok_or("容量计算溢出")?)
        .ok_or("输入容量不足以支付全部输出 + 手续费")?;
    let mut builder = TransactionBuilder::default().cell_dep(sighash_dep.clone());
    if cwbtc {
        builder = builder.cell_dep(cwbtc_cell_dep());
    }
    for c in inputs {
        builder = builder.input(
            CellInput::new_builder()
                .previous_output(c.outpoint.clone())
                .build(),
        );
    }
    for (i, p) in planned.iter().enumerate() {
        let cap = if i == planned.len() - 1 { last_cap } else { p.capacity };
        let lock = if p.destination { dest_lock } else { self_lock };
        let mut ob = CellOutput::new_builder()
            .lock(lock.clone())
            .capacity(Capacity::shannons(cap).pack());
        if let Some(tok) = p.token_base {
            ob = ob.type_(Some(cwbtc_type_script()).pack());
            builder = builder.output(ob.build());
            builder = builder.output_data(Bytes::from(tok.to_le_bytes().to_vec()).pack());
        } else {
            builder = builder.output(ob.build());
            builder = builder.output_data(Bytes::new().pack());
        }
    }
    Ok(builder.build())
}

struct BuiltTx {
    view: TransactionView,
    tx_hash: String,
    fee: u64,
    /// Final outputs with the exact fee already deducted from the last one
    /// (what the evidence file and validators must use).
    final_outputs: Vec<PlannedOutput>,
}

#[allow(clippy::too_many_arguments)]
fn finalize(
    inputs: &[RawCell],
    planned: &[PlannedOutput],
    self_lock: &Script,
    dest_lock: &Script,
    cwbtc: bool,
    sighash_dep: &CellDep,
    max_fee: u64,
) -> Result<BuiltTx, String> {
    let build_with = |fee: u64| -> Result<TransactionView, String> {
        assemble(inputs, planned, self_lock, dest_lock, cwbtc, sighash_dep, fee)
    };
    // Mirror sign_tx's one 65-byte lock and empty trailing group witnesses.
    // Capacity is fixed-width, so changing the fee cannot change this size.
    let draft = build_with(PROVISIONAL_FEE_SHANNONS)?;
    let first = WitnessArgs::new_builder()
        .lock(Some(Bytes::from(vec![0u8; 65])).pack())
        .build();
    let mut witnesses = vec![first.as_bytes().pack()];
    witnesses.resize(inputs.len(), Bytes::new().pack());
    let sized = draft.as_advanced_builder().set_witnesses(witnesses).build();
    let weight = pudge::tx_weight(sized.data().as_bytes().len(), CYCLE_BUDGET);
    let fee = pudge::fee_for_weight(weight) + FEE_MARGIN_SHANNONS;
    if fee > max_fee {
        return Err(format!(
            "计算手续费 {fee} shannons 超过上限 {max_fee}；已中止，未广播"
        ));
    }
    let view = build_with(fee)?;
    let tx_hash = format!("0x{}", hex_encode(view.hash().as_slice()));
    // Recompute the final outputs (last one reduced by the exact fee).
    let total_in: u64 = inputs.iter().map(|c| c.capacity).sum();
    let head_sum: u64 = planned[..planned.len() - 1].iter().map(|p| p.capacity).sum();
    let last_cap = total_in
        .checked_sub(head_sum.checked_add(fee).ok_or("容量计算溢出")?)
        .ok_or("输入容量不足以支付全部输出 + 手续费")?;
    let mut final_outputs = planned.to_vec();
    let last = final_outputs.len() - 1;
    final_outputs[last].capacity = last_cap;
    // Minimum occupied capacity per ACTUAL output (destination locks may be
    // larger than the standard sighash lock, so fixed 61/146 constants are
    // not sufficient here).
    for (i, p) in final_outputs.iter().enumerate() {
        let lock = if p.destination { dest_lock } else { self_lock };
        let mut ob = CellOutput::new_builder()
            .lock(lock.clone())
            .capacity(Capacity::shannons(p.capacity).pack());
        let data_len = if let Some(_tok) = p.token_base {
            ob = ob.type_(Some(cwbtc_type_script()).pack());
            16
        } else {
            0
        };
        let occupied = ob
            .build()
            .occupied_capacity(Capacity::bytes(data_len).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        if p.capacity < occupied.as_u64() {
            return Err(format!(
                "输出 {} 容量 {} shannons 低于实际占用 {}（扣除精确手续费后）；已中止",
                i + 1,
                p.capacity,
                occupied.as_u64()
            ));
        }
    }
    Ok(BuiltTx { view, tx_hash, fee, final_outputs })
}

// ---------------------------------------------------------------------------
// Evidence persistence (crash-safe, no-clobber)
// ---------------------------------------------------------------------------
//
// Publish protocol, hardening against two failure modes:
//   * Concurrent same-tag use: a per-process unique temp file is written and
//     synced, then published with `hard_link`, which fails atomically with
//     `AlreadyExists` when the tag is taken — no TOCTOU window and a second
//     process can never replace a committed evidence file.
//   * Power loss: the temp file is fsynced before publish and the parent
//     directory is fsynced after, so once `save_evidence_new` returns, the
//     evidence survives a crash even if the broadcast that follows is lost
//     (recovery: `status`/`resend` by tag).

fn evidence_path(dir: &Path, tag: &str) -> PathBuf {
    dir.join(format!("{tag}.json"))
}

/// Tags name evidence files; constrain them to a short safe ASCII set so a
/// tag can never escape the evidence directory, and so a tampered evidence
/// file cannot redirect read-back writes (read-back also re-checks the tag).
fn valid_tag(tag: &str) -> Result<(), String> {
    let ok = !tag.is_empty()
        && tag.len() <= 64
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "非法 tag {tag:?}：仅允许 1-64 位 ASCII 字母数字与 - _ ."
        ))
    }
}

fn unique_tmp_path(dir: &Path, tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    dir.join(format!(".{tag}.{}.{}.tmp", std::process::id(), nanos))
}

fn write_sync(path: &Path, contents: &[u8]) -> Result<(), String> {
    use std::io::Write;
    // Exclusive create: a collision must error out, never truncate a file
    // that may already have been hard-linked into place.
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    f.write_all(contents)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    f.sync_all().map_err(|e| format!("fsync {}: {e}", path.display()))
}

fn fsync_dir(dir: &Path) -> Result<(), String> {
    let d = fs::File::open(dir).map_err(|e| format!("open dir {} for fsync: {e}", dir.display()))?;
    d.sync_all().map_err(|e| format!("fsync dir {}: {e}", dir.display()))
}

/// Fsync `dir` and every ancestor up to the filesystem root. Unconditional:
/// never infers "already durable" from an `exists()` snapshot (another
/// process may have created a level and died before its own fsync, and a
/// power loss right after our broadcast must not lose the whole directory).
/// Relative paths are first resolved against the current directory: the
/// parent of a single-segment relative path is the empty path, which is not
/// openable, so the walk must run on the absolute form.
fn fsync_dir_and_ancestors(dir: &Path) -> Result<(), String> {
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("current_dir: {e}"))?
            .join(dir)
    };
    fsync_dir(&abs)?;
    let mut prev = abs.as_path();
    while let Some(p) = prev.parent() {
        if p == prev || p.as_os_str().is_empty() {
            break;
        }
        fsync_dir(p)?;
        prev = p;
    }
    Ok(())
}

/// Create `dir` if needed and make the whole path durable after a power loss.
fn create_dir_all_synced(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create evidence dir: {e}"))?;
    fsync_dir_and_ancestors(dir)
}

fn save_evidence_new(dir: &Path, ev: &TxEvidence) -> Result<PathBuf, String> {
    create_dir_all_synced(dir)?;
    let path = evidence_path(dir, &ev.tag);
    let tmp = unique_tmp_path(dir, &ev.tag);
    let body = serde_json::to_vec_pretty(ev).map_err(|e| e.to_string())?;
    write_sync(&tmp, &body)?;
    // Atomic no-clobber publish: hard link creation fails if the tag exists.
    match fs::hard_link(&tmp, &path) {
        Ok(()) => {
            fsync_dir(dir)?;
            let _ = fs::remove_file(&tmp);
            Ok(path)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp);
            Err(format!(
                "证据标签 {} 已存在（{}）；禁止覆盖，换 tag 或用 status/resend",
                ev.tag,
                path.display()
            ))
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(format!("publish evidence {}: {e}", path.display()))
        }
    }
}

fn load_evidence(dir: &Path, tag: &str) -> Result<TxEvidence, String> {
    valid_tag(tag)?;
    let path = evidence_path(dir, tag);
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("read evidence {}: {e}", path.display()))?;
    let ev: TxEvidence =
        serde_json::from_str(&text).map_err(|e| format!("parse evidence: {e}"))?;
    if ev.tag != tag {
        return Err(format!(
            "证据文件 tag 不匹配：文件名 {tag} vs 内容 {}（文件可能被篡改）",
            ev.tag
        ));
    }
    Ok(ev)
}

fn update_evidence(dir: &Path, ev: &TxEvidence) -> Result<(), String> {
    // Updates replace our own file: unique tmp + fsync + atomic rename.
    let tmp = unique_tmp_path(dir, &ev.tag);
    let body = serde_json::to_vec_pretty(ev).map_err(|e| e.to_string())?;
    write_sync(&tmp, &body)?;
    fs::rename(&tmp, evidence_path(dir, &ev.tag)).map_err(|e| format!("commit evidence: {e}"))?;
    fsync_dir(dir)
}

// ---------------------------------------------------------------------------
// CLI-side pending occupancy registry (per wallet)
// ---------------------------------------------------------------------------
// The `--db` snapshot is only a moment-in-time view: the sender can persist a
// batch using the same input right after the snapshot, and after an unclear
// broadcast response the same inputs could otherwise be re-signed under a new
// tag. This registry records, per wallet, every input a faucet-ops tx has
// claimed. Properties:
//   * Lives in a DEDICATED `.pending/` subdirectory: no tag (which cannot
//     contain '/') can ever collide with an evidence or registry file.
//   * Corrupt/unreadable registry is an error (fail closed), never an empty
//     map that would allow double-claiming.
//   * All mutations run under a per-wallet file lock, and claim is a single
//     atomic check-and-insert: an input registered to a DIFFERENT tag is a
//     conflict that refuses the new transaction.
//   * `resend` binds to the registry: it refuses to broadcast inputs whose
//     claim is missing (e.g. after `release` or a lost registration).

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingEntry {
    tag: String,
    tx_hash: String,
    updated_at_unix: i64,
}

fn pending_dir(dir: &Path) -> PathBuf {
    dir.join(".pending")
}

fn pending_path(dir: &Path, wallet_address: &str) -> PathBuf {
    pending_dir(dir).join(format!("{wallet_address}.json"))
}

/// Strict load: a corrupt or unreadable registry aborts the operation instead
/// of masquerading as an empty one.
fn load_pending_strict(
    dir: &Path,
    wallet_address: &str,
) -> Result<std::collections::HashMap<String, PendingEntry>, String> {
    let path = pending_path(dir, wallet_address);
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("待定台账 {} 损坏或格式非法（已按失败关闭处理，禁止继续）: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(format!("读取待定台账 {}: {e}", path.display())),
    }
}

fn save_pending(
    dir: &Path,
    wallet_address: &str,
    map: &std::collections::HashMap<String, PendingEntry>,
) -> Result<(), String> {
    create_dir_all_synced(&pending_dir(dir))?;
    let tmp = unique_tmp_path(&pending_dir(dir), &format!("pending-{wallet_address}"));
    let body = serde_json::to_vec_pretty(map).map_err(|e| e.to_string())?;
    write_sync(&tmp, &body)?;
    fs::rename(&tmp, pending_path(dir, wallet_address))
        .map_err(|e| format!("commit pending registry: {e}"))?;
    fsync_dir(&pending_dir(dir))?;
    Ok(())
}

/// Kernel advisory lock (flock) on the per-wallet registry lock file. The
/// kernel releases the lock automatically when the process dies, so a killed
/// or crashed operator can never wedge the wallet behind a stale lock file.
struct WalletLock(fs::File);

impl WalletLock {
    fn acquire(dir: &Path, wallet_address: &str) -> Result<Self, String> {
        create_dir_all_synced(&pending_dir(dir))?;
        let path = pending_dir(dir).join(format!(".lock-{wallet_address}"));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| format!("open pending lock {}: {e}", path.display()))?;
        let fd = std::os::unix::io::AsRawFd::as_raw_fd(&file);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Self(file));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "待定台账锁 {} 获取超时（10s）；确认没有其他 faucet-ops 进程在操作该钱包",
                        path.display()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            } else {
                return Err(format!("flock {}: {err}", path.display()));
            }
        }
    }
}

impl Drop for WalletLock {
    fn drop(&mut self) {
        let fd = std::os::unix::io::AsRawFd::as_raw_fd(&self.0);
        let _ = unsafe { libc::flock(fd, libc::LOCK_UN) };
    }
}

fn with_pending_lock<T>(
    dir: &Path,
    wallet_address: &str,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let _guard = WalletLock::acquire(dir, wallet_address)?;
    f()
}

/// Atomic check-and-claim: refuses when any input is already claimed by a
/// DIFFERENT tag; inserts/renews entries for `tag` otherwise.
fn cell_ids(inputs: &[RawCell]) -> Vec<String> {
    inputs.iter().map(|c| c.id()).collect()
}

/// Lock-held variant of claim (callers holding `WalletLock` use this so the
/// claim and the broadcast that follows stay serialized against release).
fn claim_locked(
    dir: &Path,
    wallet_address: &str,
    tag: &str,
    tx_hash: &str,
    ids: &[String],
) -> Result<(), String> {
    let mut pending = load_pending_strict(dir, wallet_address)?;
    for id in ids {
        if let Some(e) = pending.get(id) {
            if e.tag != tag {
                return Err(format!(
                    "输入 {} 已被 tag {}（tx {}）占用；先等其确认或人工核查后 `release --tag {}`，禁止并发双花",
                    id, e.tag, e.tx_hash, e.tag
                ));
            }
        }
    }
    for id in ids {
        pending.insert(
            id.clone(),
            PendingEntry { tag: tag.into(), tx_hash: tx_hash.into(), updated_at_unix: now_unix() },
        );
    }
    save_pending(dir, wallet_address, &pending)
}

#[cfg(test)]
fn claim_pending(
    dir: &Path,
    wallet_address: &str,
    tag: &str,
    tx_hash: &str,
    ids: &[String],
) -> Result<(), String> {
    with_pending_lock(dir, wallet_address, || {
        claim_locked(dir, wallet_address, tag, tx_hash, ids)
    })
}

/// `resend` precondition: every evidence input must still be claimed by this
/// tag. A released/cleared/missing claim blocks the replay (the operator must
/// consciously start a new tagged transaction or fix the registry).
/// Lock-held assertion that every id is still claimed by `tag` AND that the
/// claim's recorded tx_hash matches `tx_hash` (binds the replay to the exact
/// persisted transaction).
fn assert_claimed_locked(
    dir: &Path,
    wallet_address: &str,
    tag: &str,
    tx_hash: &str,
    ids: &[String],
) -> Result<(), String> {
    let pending = load_pending_strict(dir, wallet_address)?;
    for id in ids {
        match pending.get(id) {
            Some(e) if e.tag == tag && e.tx_hash == tx_hash => {}
            Some(e) if e.tag == tag => {
                return Err(format!(
                    "输入 {} 的台账 tx_hash {} 与证据 tx_hash {} 不符；拒绝重播，保持人工核查",
                    id, e.tx_hash, tx_hash
                ))
            }
            Some(e) => {
                return Err(format!(
                    "输入 {} 现属 tag {}，与证据 tag {} 不符；拒绝重播",
                    id, e.tag, tag
                ))
            }
            None => {
                return Err(format!(
                    "输入 {} 不在待定台账（可能已 release 或登记丢失）；拒绝无占用重播，请人工核查后用新 tag 重签",
                    id
                ))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn assert_claimed(
    dir: &Path,
    wallet_address: &str,
    tag: &str,
    tx_hash: &str,
    ids: &[String],
) -> Result<(), String> {
    with_pending_lock(dir, wallet_address, || {
        assert_claimed_locked(dir, wallet_address, tag, tx_hash, ids)
    })
}

fn clear_pending_tag(dir: &Path, wallet_address: &str, tag: &str) -> Result<(), String> {
    with_pending_lock(dir, wallet_address, || {
        let mut pending = load_pending_strict(dir, wallet_address)?;
        let before = pending.len();
        pending.retain(|_, e| e.tag != tag);
        if pending.len() != before {
            save_pending(dir, wallet_address, &pending)?;
        }
        Ok(())
    })
}

fn pending_count(dir: &Path, wallet_address: &str) -> usize {
    load_pending_strict(dir, wallet_address).map(|m| m.len()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

struct Gate {
    client: CkbRpcClient,
    indexer: IndexerRpcClient,
    sighash_dep: CellDep,
    occupied: HashSet<String>,
}

fn connect_gate(cli: &Cli) -> Result<Gate, String> {
    let client = CkbRpcClient::new(cli.rpc.as_str());
    pudge::verify_network(&client).map_err(|e| e.to_string())?;
    let dep = sighash_cell_dep(&client, cli.cell_dep_file.as_deref())?;
    let indexer = IndexerRpcClient::new(cli.indexer.as_str());
    let occupied = match &cli.db {
        Some(db) => occupied_from_db(db)?,
        None => HashSet::new(),
    };
    Ok(Gate { client, indexer, sighash_dep: dep, occupied })
}

fn load_wallet(path: &Path) -> Result<PudgeSecrets, String> {
    pudge::load_secrets(path).map_err(|e| format!("load secrets {}: {e}", path.display()))
}

/// Stable wallet key for `.pending` files and flock paths. Intentionally kept
/// as the legacy Bech32 address (derived from the lock script) so ledgers and
/// locks written by pre-upgrade versions on persistent volumes keep the exact
/// same filenames and remain authoritative. Public display uses `wallet.address`.
fn ledger_wallet_key_from_lock(lock: &Script) -> String {
    pudge::legacy_ledger_address_of_lock(lock)
}

/// Derive the stable ledger/flock key from an evidence `wallet_address` that
/// may be encoded as either legacy short or CKB2021 long.
fn lock_from_address_str(address: &str) -> Result<Script, String> {
    let parsed = parse_pudge_address(address.trim()).map_err(|e| format!("解析钱包地址: {e}"))?;
    let hash_type = ScriptHashType::try_from(parsed.hash_type)
        .map_err(|_| format!("不支持的钱包 hash_type {}", parsed.hash_type))?;
    Ok(Script::new_builder()
        .code_hash(Byte32::from_slice(&parsed.code_hash).map_err(|e| e.to_string())?)
        .hash_type(<ScriptHashType as Into<ckb_types::packed::Byte>>::into(hash_type))
        .args(Bytes::from(parsed.args).pack())
        .build())
}

fn ledger_wallet_key_from_address(address: &str) -> Result<String, String> {
    Ok(ledger_wallet_key_from_lock(&lock_from_address_str(address)?))
}

fn destination_lock(to: &str) -> Result<(Script, String), String> {
    let addr = if to.starts_with("ckt1") {
        to.to_string()
    } else {
        let secrets = load_wallet(Path::new(to))?;
        secrets.address.clone()
    };
    let parsed = parse_pudge_address(&addr).map_err(|e| format!("解析目标地址: {e}"))?;
    let hash_type = ScriptHashType::try_from(parsed.hash_type)
        .map_err(|_| format!("不支持的目标 hash_type {}", parsed.hash_type))?;
    let lock = Script::new_builder()
        .code_hash(Byte32::from_slice(&parsed.code_hash).map_err(|e| e.to_string())?)
        .hash_type(<ScriptHashType as Into<ckb_types::packed::Byte>>::into(hash_type))
        .args(Bytes::from(parsed.args).pack())
        .build();
    Ok((lock, addr))
}

fn spendable<'a>(
    cells: &'a [RawCell],
    tip: u64,
    min_conf: u64,
    occupied: &HashSet<String>,
) -> Vec<&'a RawCell> {
    cells
        .iter()
        .filter(|c| c.block_number + min_conf <= tip && !occupied.contains(&c.id()))
        .collect()
}

/// Node-verify every candidate input of a SPENDING command. Verification
/// failures and RPC errors abort the whole command (fail closed): a sweep
/// must never silently degrade into a partial recovery.
fn verify_inputs(client: &CkbRpcClient, cells: &[&RawCell], wallet_lock: &Script) -> Result<(), String> {
    for c in cells {
        verify_input_node(client, c, wallet_lock)?;
    }
    Ok(())
}

fn cmd_cells(cli: &Cli, secrets_path: &Path, asset: AssetArg) -> Result<(), String> {
    let gate = connect_gate(cli)?;
    let wallet = load_wallet(secrets_path)?;
    let lock = wallet.lock_script().clone();
    let tip = indexer_tip(&gate.indexer)?;
    let all = collect_cells(&gate.indexer, &lock, true)?;
    println!("钱包: {} ({})", wallet.address, asset.as_str());
    println!("indexer tip: {tip}, min_confirmations: {}", cli.min_confirmations);
    if let Some(db) = &cli.db {
        println!("排除在途占用: {} 个 outpoint（来自 {}）", gate.occupied.len(), db.display());
    }
    let mut total_cap = 0u64;
    let mut total_tok = 0u128;
    for c in &all {
        let conf = tip.saturating_sub(c.block_number);
        let kind = if c.is_cwbtc_token() {
            "cWBTC"
        } else if c.is_plain_ckb() {
            "plain"
        } else {
            "other"
        };
        let ok = c.block_number + cli.min_confirmations <= tip
            && !gate.occupied.contains(&c.id())
            && verify_input_node(&gate.client, c, &lock).is_ok();
        if ok {
            total_cap += c.capacity;
            total_tok += c.token_base().unwrap_or(0);
        }
        let tok = c.token_base().map(|t| format!("{t}")).unwrap_or_else(|| "-".into());
        let verified = if verify_input_node(&gate.client, c, &lock).is_ok() { "ok" } else { "mismatch/err" };
        println!(
            "  {} cap={:.8} CKB token={tok} conf={conf} kind={kind} verified={verified} spendable={ok}",
            c.id(),
            c.capacity as f64 / CKB_SHANNONS as f64
        );
    }
    println!(
        "可花合计: {:.8} CKB{}",
        total_cap as f64 / CKB_SHANNONS as f64,
        if asset == AssetArg::Cwbtc {
            format!(", {:.2} cWBTC ({} base)", total_tok as f64 / 1e8, total_tok)
        } else {
            String::new()
        }
    );
    Ok(())
}

fn print_plan(kind: &str, inputs: &[RawCell], planned: &[PlannedOutput], dest: Option<&str>) {
    println!("== {kind} 计划 ==");
    if let Some(d) = dest {
        println!("  目标地址: {d}");
    }
    for c in inputs {
        println!(
            "  输入  {} cap={:.8} CKB token={:?}",
            c.id(),
            c.capacity as f64 / CKB_SHANNONS as f64,
            c.token_base()
        );
    }
    for (i, p) in planned.iter().enumerate() {
        println!(
            "  输出{} cap={:.8} CKB token={:?} -> {}",
            i + 1,
            p.capacity as f64 / CKB_SHANNONS as f64,
            p.token_base,
            if p.destination { "destination" } else { "self" }
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn execute(
    cli: &Cli,
    gate: &Gate,
    wallet: &PudgeSecrets,
    kind: &str,
    asset: AssetArg,
    tag: &str,
    inputs: &[RawCell],
    planned: Vec<PlannedOutput>,
    dest: Option<(&Script, String)>,
    max_fee: u64,
    send: bool,
) -> Result<(), String> {
    let (dest_lock, dest_addr) = match dest {
        Some((l, a)) => (l.clone(), Some(a)),
        None => (wallet.lock_script().clone(), None),
    };
    let built = finalize(
        inputs,
        &planned,
        wallet.lock_script(),
        &dest_lock,
        asset == AssetArg::Cwbtc,
        &gate.sighash_dep,
        max_fee,
    )?;
    if asset == AssetArg::Cwbtc {
        validate_sweep_cwbtc(inputs, &built.final_outputs, built.fee)?;
    }
    print_plan(kind, inputs, &built.final_outputs, dest_addr.as_deref());
    println!("  预计手续费: {} shannons ({:.8} CKB)", built.fee, built.fee as f64 / CKB_SHANNONS as f64);
    println!("  tx_hash: {}", built.tx_hash);
    if !send {
        println!("dry-run：未保存证据、未广播。确认无误后加 --send 执行。");
        return Ok(());
    }
    valid_tag(tag)?;
    if !cli.sender_paused_ack {
        return Err(
            "spending 需要显式维护确认：请先暂停并排空发送器（`FAUCET_NO_SENDER=true docker compose up -d --no-deps faucet`，核对 `inventory_snapshot` 无在途批次），再加 --sender-paused-ack".into(),
        );
    }
    let signed = wallet.sign(built.view).map_err(|e| e.to_string())?;
    let ev = TxEvidence {
        tag: tag.to_string(),
        kind: kind.to_string(),
        asset: asset.as_str().to_string(),
        network: "ckb_testnet".into(),
        rpc: cli.rpc.clone(),
        wallet_address: wallet.address.clone(),
        destination_address: dest_addr,
        inputs: inputs
            .iter()
            .map(|c| EvidenceCell {
                outpoint: Some(c.id()),
                capacity_shannons: c.capacity,
                token_base: c.token_base(),
                lock: "self".into(),
            })
            .collect(),
        outputs: built
            .final_outputs
            .iter()
            .map(|p| EvidenceCell {
                outpoint: None,
                capacity_shannons: p.capacity,
                token_base: p.token_base,
                lock: if p.destination { "destination" } else { "self" }.into(),
            })
            .collect(),
        fee_shannons: built.fee,
        tx_hash: built.tx_hash.clone(),
        tx_hex: format!("0x{}", hex_encode(&signed.data().as_bytes())),
        created_at_unix: now_unix(),
        sent: false,
        sent_at_unix: None,
        last_status: None,
    };
    let path = save_evidence_new(&cli.evidence_dir, &ev)?;
    println!("证据已原子落盘: {}", path.display());
    // Claim and broadcast under ONE wallet lock: a release (or another claim)
    // can never slip between the check and the broadcast. The lock also pins
    // the inputs until the node's response is known.
    let wallet_key = ledger_wallet_key_from_lock(wallet.lock_script());
    let wallet_lock = WalletLock::acquire(&cli.evidence_dir, &wallet_key)?;
    let broadcast = (|| -> Result<String, String> {
        claim_locked(&cli.evidence_dir, &wallet_key, tag, &built.tx_hash, &cell_ids(inputs))?;
        // Test/debug hook: lets an external observer verify that evidence and
        // the claim exist before the broadcast leaves the process.
        if let Ok(secs) = std::env::var("FAUCET_OPS_PAUSE_BEFORE_BROADCAST_SECS") {
            if let Ok(n) = secs.parse::<u64>() {
                if n > 0 {
                    eprintln!("(pause {n}s before broadcast: evidence+claim persisted)");
                    std::thread::sleep(std::time::Duration::from_secs(n));
                }
            }
        }
        let json_tx: json::Transaction = signed.data().into();
        gate.client
            .send_transaction(json_tx, Some(json::OutputsValidator::Passthrough))
            .map(|h| format!("{h}"))
            .map_err(|e| e.to_string())
    })();
    let result = match broadcast {
        Ok(returned) => {
            // The node must return the exact hash of the bytes we sent.
            let same = returned
                .trim_start_matches("0x")
                .eq_ignore_ascii_case(built.tx_hash.trim_start_matches("0x"));
            if !same {
                Err(format!(
                    "节点返回哈希 {returned} 与本地交易哈希 {} 不一致：禁止按新哈希记录状态，保持人工核查（证据与台账已保留）",
                    built.tx_hash
                ))
            } else {
                let mut ev = ev;
                ev.sent = true;
                ev.sent_at_unix = Some(now_unix());
                update_evidence(&cli.evidence_dir, &ev)?;
                println!("已广播: {returned}");
                println!("跟踪确认: faucet-ops status --tag {tag} --wait 600");
                Ok(())
            }
        }
        Err(e) => Err(format!(
            "广播失败: {e}\n  证据与待定台账已保留：先 `faucet-ops status --tag {tag}` 查链；\n  响应不明用 `resend --tag {tag}` 重播原字节；确认丢弃后 `release --tag {tag} --confirm`。"
        )),
    };
    drop(wallet_lock);
    result
}

fn cmd_split(cli: &Cli, secrets_path: &Path, tag: &str, input: &str, outputs: &[String], max_fee_ckb: &str, send: bool) -> Result<(), String> {
    let gate = connect_gate(cli)?;
    let wallet = load_wallet(secrets_path)?;
    let specs: Vec<u64> = outputs.iter().map(|s| parse_ckb(s)).collect::<Result<_, _>>()?;
    let max_fee = parse_ckb(max_fee_ckb)?;
    let op = parse_outpoint(input)?;
    let all = collect_cells(&gate.indexer, wallet.lock_script(), true)?;
    let cell = all
        .iter()
        .find(|c| c.id() == outpoint_id(&op))
        .ok_or_else(|| format!("输入 {} 不是该钱包的 live cell（索引器未返回）", input))?;
    if !cell.is_plain_ckb() {
        return Err("输入 cell 必须是普通 CKB（无 type、空 data）；代币 cell 请用 sweep 处理".into());
    }
    if gate.occupied.contains(&cell.id()) {
        return Err(format!("输入 {} 被在途批次占用（input_occupancies），禁止拆分", input));
    }
    let tip = indexer_tip(&gate.indexer)?;
    if cell.block_number + cli.min_confirmations > tip {
        return Err(format!(
            "输入确认数不足（block {} + {} > tip {}）",
            cell.block_number, cli.min_confirmations, tip
        ));
    }
    // Strict node verification (lock/capacity/type/data must match the indexer).
    verify_input_node(&gate.client, cell, wallet.lock_script())?;
    let planned = plan_split(cell.capacity, &specs)?;
    execute(cli, &gate, &wallet, "split", AssetArg::Ckb, tag, std::slice::from_ref(cell), planned, None, max_fee, send)
}

fn cmd_sweep(cli: &Cli, secrets_path: &Path, to: &str, asset: AssetArg, tag: &str, max_fee_ckb: &str, send: bool) -> Result<(), String> {
    let gate = connect_gate(cli)?;
    let wallet = load_wallet(secrets_path)?;
    let (dest_lock, dest_addr) = destination_lock(to)?;
    if dest_lock == *wallet.lock_script() {
        return Err("目标地址与来源钱包相同，无需 sweep".into());
    }
    let max_fee = parse_ckb(max_fee_ckb)?;
    let tip = indexer_tip(&gate.indexer)?;
    let all = collect_cells(&gate.indexer, wallet.lock_script(), true)?;
    let candidates = spendable(&all, tip, cli.min_confirmations, &gate.occupied);
    // Fail closed: any candidate that fails strict node verification aborts
    // the whole command instead of silently degrading to a partial sweep.
    verify_inputs(&gate.client, &candidates, wallet.lock_script())?;
    let tokens: Vec<RawCell> = candidates.iter().filter(|c| c.is_cwbtc_token()).map(|c| (*c).clone()).collect();
    let plain: Vec<RawCell> = candidates.iter().filter(|c| c.is_plain_ckb()).map(|c| (*c).clone()).collect();
    let (inputs, planned) = match asset {
        AssetArg::Ckb => {
            if plain.is_empty() {
                return Err("没有可花的普通 CKB cell（确认数/占用/live 不满足）".into());
            }
            (plain, vec![plan_sweep_ckb()])
        }
        AssetArg::Cwbtc => {
            if tokens.is_empty() {
                return Err("没有可花的 cWBTC 代币 cell".into());
            }
            let mut ins = tokens.clone();
            ins.extend(plain.iter().cloned());
            (ins, plan_sweep_cwbtc(&tokens, &plain)?)
        }
    };
    let skipped = all.len() - inputs.len();
    if skipped > 0 {
        println!("提示: {skipped} 枚 cell 未满足条件（未确认/被占用/非目标资产），保留在来源钱包。");
    }
    execute(cli, &gate, &wallet, "sweep", asset, tag, &inputs, planned, Some((&dest_lock, dest_addr)), max_fee, send)
}

fn tx_status(client: &CkbRpcClient, tx_hash: &str) -> Result<String, String> {
    let hash = H256::from_str(tx_hash.trim_start_matches("0x"))
        .map_err(|e| format!("tx_hash: {e}"))?;
    let res = client
        .get_transaction(hash)
        .map_err(|e| format!("get_transaction: {e}"))?;
    match res {
        Some(tx) => Ok(format!("{:?}", tx.tx_status.status)),
        None => Ok("Unknown".to_string()),
    }
}

fn cmd_status(cli: &Cli, tag: &str, wait: u64) -> Result<u8, String> {
    use std::time::{Duration, Instant};
    let mut ev = load_evidence(&cli.evidence_dir, tag)?;
    let client = CkbRpcClient::new(ev.rpc.as_str());
    pudge::verify_network(&client).map_err(|e| e.to_string())?;
    let start = Instant::now();
    loop {
        let st = tx_status(&client, &ev.tx_hash)?;
        ev.last_status = Some(st.clone());
        update_evidence(&cli.evidence_dir, &ev)?;
        println!("{tag}: {st} (tx {})", ev.tx_hash);
        if st == "Committed" {
            // Terminal: inputs are spent on-chain; free the pending registry.
            let wallet_key = ledger_wallet_key_from_address(&ev.wallet_address)?;
            clear_pending_tag(&cli.evidence_dir, &wallet_key, tag)?;
            return Ok(0);
        }
        if st == "Rejected" {
            eprintln!("交易被拒绝，保留输入占用，请人工核查");
            return Ok(4);
        }
        let remaining = Duration::from_secs(wait).saturating_sub(start.elapsed());
        if remaining.is_zero() {
            eprintln!("交易尚未确认，保留输入占用");
            return Ok(3);
        }
        std::thread::sleep(remaining.min(Duration::from_secs(5)));
    }
}

fn cmd_resend(cli: &Cli, tag: &str) -> Result<(), String> {
    if !cli.sender_paused_ack {
        return Err(
            "resend 会广播链上交易，同样需要维护确认：确认发送器仍处于暂停排空状态后加 --sender-paused-ack".into(),
        );
    }
    let mut ev = load_evidence(&cli.evidence_dir, tag)?;
    let client = CkbRpcClient::new(ev.rpc.as_str());
    pudge::verify_network(&client).map_err(|e| e.to_string())?;
    // Decode the ACTUAL inputs from the persisted signed bytes (never the
    // evidence summary, which could be stale or incomplete).
    let bytes = hex::decode(ev.tx_hex.trim_start_matches("0x"))
        .map_err(|e| format!("decode tx_hex: {e}"))?;
    let tx = ckb_types::packed::Transaction::from_slice(&bytes)
        .map_err(|e| format!("molecule tx: {e}"))?;
    // Local identity first: CKB's tx hash commits to the RAW transaction
    // (witnesses excluded), so hash the decoded raw bytes and require it to
    // match the evidence hash BEFORE any registry or network check.
    let raw_bytes = tx.raw().as_bytes();
    let local_hash = format!("0x{}", hex_encode(&ckb_hash::blake2b_256(&raw_bytes)));
    if !local_hash
        .trim_start_matches("0x")
        .eq_ignore_ascii_case(ev.tx_hash.trim_start_matches("0x"))
    {
        return Err(format!(
            "存盘交易本地哈希 {local_hash} 与证据哈希 {} 不符；拒绝重播，保持人工核查",
            ev.tx_hash
        ));
    }
    let ids: Vec<String> = tx
        .raw()
        .inputs()
        .into_iter()
        .map(|i| outpoint_id(&i.previous_output()))
        .collect();
    if ids.is_empty() {
        return Err("存盘交易没有输入；拒绝重播".into());
    }
    let mut unique = std::collections::HashSet::new();
    if ids.iter().any(|id| !unique.insert(id.clone())) {
        return Err("存盘交易包含重复输入 outpoint；拒绝重播".into());
    }
    if let Some(db) = &cli.db {
        let occupied = occupied_from_db(db)?;
        if ids.iter().any(|id| occupied.contains(id)) {
            return Err("存盘交易输入仍被 input_occupancies 占用，拒绝重播".into());
        }
    }
    // Assert and replay under ONE wallet lock so a release cannot slip
    // between the check and the broadcast.
    let wallet_key = ledger_wallet_key_from_address(&ev.wallet_address)?;
    let wallet_lock = WalletLock::acquire(&cli.evidence_dir, &wallet_key)?;
    let replay = (|| -> Result<String, String> {
        assert_claimed_locked(&cli.evidence_dir, &wallet_key, tag, &ev.tx_hash, &ids)?;
        let json_tx: json::Transaction = tx.into();
        client
            .send_transaction(json_tx, Some(json::OutputsValidator::Passthrough))
            .map(|h| format!("{h}"))
            .map_err(|e| e.to_string())
    })();
    let result = match replay {
        Ok(returned) => {
            let same = returned
                .trim_start_matches("0x")
                .eq_ignore_ascii_case(ev.tx_hash.trim_start_matches("0x"));
            if !same {
                Err(format!(
                    "节点返回哈希 {returned} 与证据哈希 {} 不一致：禁止按新哈希更新状态，保持人工核查",
                    ev.tx_hash
                ))
            } else {
                ev.sent = true;
                ev.sent_at_unix = Some(now_unix());
                update_evidence(&cli.evidence_dir, &ev)?;
                println!("重播成功: {returned}");
                Ok(())
            }
        }
        Err(e) => Err(format!(
            "重播被拒绝或失败（原字节与证据保留）: {e}"
        )),
    };
    drop(wallet_lock);
    result
}

fn cmd_release(cli: &Cli, tag: &str, confirm: bool) -> Result<(), String> {
    if !confirm {
        return Err("release 会使该 tag 占用的输入重新可被 faucet-ops 花费；确认链上结局后请加 --confirm".into());
    }
    let ev = load_evidence(&cli.evidence_dir, tag)?;
    let wallet_key = ledger_wallet_key_from_address(&ev.wallet_address)?;
    let display_addr = faucet::pudge_cwbtc::pudge_address_of_lock(&lock_from_address_str(&ev.wallet_address)?);
    clear_pending_tag(&cli.evidence_dir, &wallet_key, tag)?;
    let remaining = pending_count(&cli.evidence_dir, &wallet_key);
    println!("已释放 tag {tag} 的待定输入（钱包 {}，剩余待定 {} 条）。", display_addr, remaining);
    println!("注意：release 后该 tag 的 resend 将被拒绝（输入不再受占用保护）。");
    Ok(())
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() {
    let cli = Cli::parse();
    let result = match &cli.cmd {
        Cmd::Cells { secrets, asset } => cmd_cells(&cli, secrets, *asset),
        Cmd::Split { secrets, tag, input, outputs, max_fee_ckb, send } => {
            cmd_split(&cli, secrets, tag, input, outputs, max_fee_ckb, *send)
        }
        Cmd::Sweep { secrets, to, asset, tag, max_fee_ckb, send } => {
            cmd_sweep(&cli, secrets, to, *asset, tag, max_fee_ckb, *send)
        }
        Cmd::Status { tag, wait } => match cmd_status(&cli, tag, *wait) {
            Ok(code) => std::process::exit(code.into()),
            Err(e) => Err(e),
        },
        Cmd::Resend { tag } => cmd_resend(&cli, tag),
        Cmd::Release { tag, confirm } => cmd_release(&cli, tag, *confirm),
    };
    if let Err(e) = result {
        eprintln!("faucet-ops: {e}");
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------
// Tests (pure planning + evidence persistence)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(cap: u64, tok: Option<u128>) -> RawCell {
        RawCell {
            outpoint: OutPoint::new_builder()
                .tx_hash(Byte32::from_slice(&[7u8; 32]).unwrap())
                .index(0u32)
                .build(),
            block_number: 0,
            capacity: cap,
            type_: if tok.is_some() { Some(cwbtc_type_script()) } else { None },
            data: tok.map(|t| Bytes::from(t.to_le_bytes().to_vec())).unwrap_or_default(),
        }
    }

    #[test]
    fn split_plan_basic_and_change_floor() {
        let o1 = 30_062 * CKB_SHANNONS;
        let outs = plan_split(100_000 * CKB_SHANNONS, &[o1, o1]).unwrap();
        assert_eq!(outs.len(), 3);
        assert_eq!(outs[0].capacity, o1);
        assert_eq!(outs[1].capacity, o1);
        assert!(!outs[2].destination && outs[2].capacity == 0, "trailing change marker");
        // change below 61 CKB (incl. provisional fee) must be rejected
        let tight = 2 * o1 + 60 * CKB_SHANNONS;
        assert!(plan_split(tight, &[o1, o1]).is_err());
        // per-output minimum
        assert!(plan_split(100_000 * CKB_SHANNONS, &[10 * CKB_SHANNONS, o1]).is_err());
        // fewer than two outputs
        assert!(plan_split(100_000 * CKB_SHANNONS, &[o1]).is_err());
    }

    #[test]
    fn sweep_ckb_plan_marks_destination() {
        let p = plan_sweep_ckb();
        assert!(p.destination);
        assert_eq!(p.token_base, None);
    }

    #[test]
    fn sweep_cwbtc_plan_and_conservation() {
        let tokens = vec![
            cell(200 * CKB_SHANNONS, Some(100_000_000_000)),
            cell(200 * CKB_SHANNONS, Some(100_000_000_000)),
        ];
        let plain = vec![cell(1_000 * CKB_SHANNONS, None)];
        let outs = plan_sweep_cwbtc(&tokens, &plain).unwrap();
        assert_eq!(outs.len(), 2);
        assert_eq!(outs[0].token_base, Some(200_000_000_000));
        assert_eq!(outs[0].capacity, 400 * CKB_SHANNONS);
        assert_eq!(outs[1].capacity, 1_000 * CKB_SHANNONS);
        assert!(outs.iter().all(|o| o.destination));
        // Conservation with the exact fee taken from the LAST output.
        let fee = 1_758u64;
        let mut final_outs = outs.clone();
        let last = final_outs.len() - 1;
        final_outs[last].capacity -= fee;
        let inputs: Vec<RawCell> = tokens.iter().chain(plain.iter()).cloned().collect();
        validate_sweep_cwbtc(&inputs, &final_outs, fee).unwrap();
        // Broken conservation is caught.
        assert!(validate_sweep_cwbtc(&inputs, &outs, fee).is_err());
        // token-only wallet: single token output absorbs the fee
        let outs2 = plan_sweep_cwbtc(&tokens, &[]).unwrap();
        assert_eq!(outs2.len(), 1);
        // tiny plain inputs (e.g. exactly 61 CKB) fold into the token output
        let tiny = vec![cell(61 * CKB_SHANNONS, None)];
        let outs3 = plan_sweep_cwbtc(&tokens, &tiny).unwrap();
        assert_eq!(outs3.len(), 1);
        assert_eq!(outs3[0].capacity, 400 * CKB_SHANNONS + 61 * CKB_SHANNONS);
        // zero token balance refused
        let zero = vec![cell(146 * CKB_SHANNONS, Some(0))];
        assert!(plan_sweep_cwbtc(&zero, &[]).is_err());
    }

    #[test]
    fn pending_registry_blocks_reuse_until_release() {
        let dir = std::env::temp_dir().join(format!("faucet-ops-pending-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let inputs = vec![cell(1000 * CKB_SHANNONS, None)];
        let ids = cell_ids(&inputs);
        claim_pending(&dir, "ckt1a", "t1", "0xabc", &ids).unwrap();
        assert!(assert_claimed(&dir, "ckt1a", "t1", "0xabc", &ids).is_ok());
        // A different tag trying to claim the same inputs is refused.
        assert!(claim_pending(&dir, "ckt1a", "t2", "0xdef", &ids).is_err());
        // A wrong tx_hash is refused (replay identity binding).
        assert!(assert_claimed(&dir, "ckt1a", "t1", "0xWRONG", &ids).is_err());
        clear_pending_tag(&dir, "ckt1a", "t1").unwrap();
        assert!(assert_claimed(&dir, "ckt1a", "t1", "0xabc", &ids).is_err());
        // Corrupt registry fails closed instead of reading as empty.
        fs::create_dir_all(pending_dir(&dir)).unwrap();
        fs::write(pending_path(&dir, "ckt1a"), b"not json").unwrap();
        assert!(claim_pending(&dir, "ckt1a", "t3", "0x999", &ids).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn evidence_and_pending_namespaces_do_not_collide() {
        // A tag that looks like a pending registry name must coexist with the
        // registry file instead of being parsed as one and overwritten.
        let dir = std::env::temp_dir().join(format!("faucet-ops-ns-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let wallet = "ckt1collision";
        let inputs = vec![cell(1000 * CKB_SHANNONS, None)];
        let ids = cell_ids(&inputs);
        claim_pending(&dir, wallet, "t1", "0xabc", &ids).unwrap();
        let mut ev = TxEvidence {
            tag: format!(".pending-{wallet}"),
            kind: "split".into(),
            asset: "ckb".into(),
            network: "ckb_testnet".into(),
            rpc: "http://x".into(),
            wallet_address: wallet.into(),
            destination_address: None,
            inputs: vec![],
            outputs: vec![],
            fee_shannons: 0,
            tx_hash: "0x00".into(),
            tx_hex: "0x".into(),
            created_at_unix: 0,
            sent: false,
            sent_at_unix: None,
            last_status: None,
        };
        let p = save_evidence_new(&dir, &ev).unwrap();
        assert!(p.exists());
        assert!(pending_path(&dir, wallet).exists(), "registry must survive the evidence write");
        // And the evidence loads back untouched by registry updates.
        ev.last_status = Some("x".into());
        update_evidence(&dir, &ev).unwrap();
        assert_eq!(load_evidence(&dir, &format!(".pending-{wallet}")).unwrap().tag, format!(".pending-{wallet}"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn relative_evidence_dir_default_shape_works() {
        // The default `--evidence-dir faucet-ops-evidence` is a single-segment
        // RELATIVE path; claim + evidence round-trip must not fail on the
        // empty parent during directory fsync. Run inside a temp cwd.
        let base = std::env::temp_dir().join(format!("faucet-ops-rel-{}" , std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let old = std::env::current_dir().unwrap();
        std::env::set_current_dir(&base).unwrap();
        let result = std::panic::catch_unwind(|| {
            let inputs = vec![cell(1000 * CKB_SHANNONS, None)];
            let ids = cell_ids(&inputs);
            claim_pending(Path::new("faucet-ops-evidence"), "ckt1rel", "t1", "0xabc", &ids)?;
            let loaded = assert_claimed(
                Path::new("faucet-ops-evidence"),
                "ckt1rel",
                "t1",
                "0xabc",
                &ids,
            );
            loaded.map(|_| ())
        });
        std::env::set_current_dir(&old).unwrap();
        result.unwrap().unwrap();
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn tag_validation_rejects_path_escapes() {
        assert!(valid_tag("../etc").is_err());
        assert!(valid_tag("a/b").is_err());
        assert!(valid_tag("ok-tag_1.2").is_ok());
    }

    #[test]
    fn occupied_from_db_keeps_every_reservation_until_deleted() {
        let dir = std::env::temp_dir().join(format!("faucet-ops-db-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("faucet.db");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            use sqlx::Connection;
            let opts = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&db)
                .create_if_missing(true);
            let mut conn = sqlx::SqliteConnection::connect_with(&opts)
                .await
                .unwrap();
            sqlx::query("CREATE TABLE batches (id INTEGER PRIMARY KEY, status TEXT, rejected_at INTEGER)")
                .execute(&mut conn).await.unwrap();
            sqlx::query("CREATE TABLE input_occupancies (batch_id INTEGER, tx_hash BLOB, output_index INTEGER, created_at INTEGER, PRIMARY KEY (tx_hash, output_index))")
                .execute(&mut conn).await.unwrap();
            sqlx::query("INSERT INTO batches (id, status, rejected_at) VALUES (1, 'broadcast', NULL), (2, 'broadcast', 123), (3, 'batched', NULL)")
                .execute(&mut conn).await.unwrap();
            sqlx::query("INSERT INTO input_occupancies VALUES (1, x'aa', 0, 0), (2, x'bb', 1, 0), (3, x'cc', 2, 0)")
                .execute(&mut conn).await.unwrap();
        });
        let occ = occupied_from_db(&db).unwrap();
        assert!(occ.contains(&format!("{}:0", hex_encode(&[0xaau8]))));
        assert!(occ.contains("bb:1"), "rejected batch remains reserved");
        assert!(occ.contains(&format!("{}:2", hex_encode(&[0xccu8]))));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn evidence_refuses_overwrite_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("faucet-ops-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ev = TxEvidence {
            tag: "t1".into(),
            kind: "split".into(),
            asset: "ckb".into(),
            network: "ckb_testnet".into(),
            rpc: "http://x".into(),
            wallet_address: "ckt1x".into(),
            destination_address: None,
            inputs: vec![],
            outputs: vec![],
            fee_shannons: 0,
            tx_hash: "0x00".into(),
            tx_hex: "0x".into(),
            created_at_unix: 0,
            sent: false,
            sent_at_unix: None,
            last_status: None,
        };
        let p = save_evidence_new(&dir, &ev).unwrap();
        assert!(p.exists());
        assert!(save_evidence_new(&dir, &ev).is_err());
        let loaded = load_evidence(&dir, "t1").unwrap();
        assert_eq!(loaded.tag, "t1");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn evidence_concurrent_same_tag_exactly_one_wins() {
        let dir = std::env::temp_dir().join(format!("faucet-ops-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mk = |tx: &str| TxEvidence {
            tag: "race".into(),
            kind: "split".into(),
            asset: "ckb".into(),
            network: "ckb_testnet".into(),
            rpc: "http://x".into(),
            wallet_address: "ckt1x".into(),
            destination_address: None,
            inputs: vec![],
            outputs: vec![],
            fee_shannons: 0,
            tx_hash: tx.into(),
            tx_hex: "0x".into(),
            created_at_unix: 0,
            sent: false,
            sent_at_unix: None,
            last_status: None,
        };
        let mut handles = Vec::new();
        for n in 0..8 {
            let d = dir.clone();
            handles.push(std::thread::spawn(move || {
                let tx = format!("0x{n:064x}");
                save_evidence_new(&d, &mk(&tx)).is_ok()
            }));
        }
        let wins = handles
            .into_iter()
            .map(|h| h.join().unwrap_or(false))
            .filter(|w| *w)
            .count();
        assert_eq!(wins, 1, "exactly one concurrent save may win per tag");
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files must be cleaned up");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn destination_lock_rejects_wrong_network_prefix() {
        assert!(destination_lock("ckb1qqqqqq").is_err());
    }

    #[test]
    fn ledger_wallet_key_matches_pre_upgrade_files_and_locks() {
        use faucet::address::{parse_pudge_address, LockScript};
        let short = LockScript::short_address(&[0x42; 20]);
        let lock = Script::new_builder()
            .code_hash(Byte32::from_slice(&parse_pudge_address(&short).unwrap().code_hash).unwrap())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![0x42u8; 20]).pack())
            .build();
        // Ledger/flock key stays byte-identical to pre-upgrade v0.1.7 names.
        assert_eq!(ledger_wallet_key_from_lock(&lock), short);
        let long = faucet::pudge_cwbtc::pudge_address_of_lock(&lock);
        assert_ne!(long, short);
        assert_eq!(ledger_wallet_key_from_address(&short).unwrap(), short);
        assert_eq!(ledger_wallet_key_from_address(&long).unwrap(), short);

        // Simulate a pending ledger + lock written by the pre-upgrade binary
        // under the short-address filename on the persistent evidence volume.
        let dir = std::env::temp_dir().join(format!("faucet-ops-ledger-compat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ids = vec!["aa:0".to_string()];
        claim_pending(&dir, &short, "old-tag", "0xabc", &ids).unwrap();
        assert!(pending_path(&dir, &short).exists());
        {
            let guard = WalletLock::acquire(&dir, &ledger_wallet_key_from_lock(&lock)).unwrap();
            assert!(dir.join(".pending").join(format!(".lock-{short}")).exists());
            drop(guard);
        }

        let new_key = ledger_wallet_key_from_address(&long).unwrap();
        assert!(
            claim_locked(&dir, &new_key, "new-tag", "0xdef", &ids).is_err(),
            "new version must refuse inputs already claimed in pre-upgrade ledger"
        );
        assert!(
            assert_claimed_locked(&dir, &new_key, "old-tag", "0xabc", &ids).is_ok(),
            "resend of pre-upgrade tag must find its existing claim"
        );
        clear_pending_tag(&dir, &new_key, "old-tag").unwrap();
        assert_eq!(pending_count(&dir, &short), 0, "release/status must clear the pre-upgrade ledger file");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cmd_release_handles_pre_upgrade_and_new_evidence_on_same_ledger() {
        use faucet::address::LockScript;
        let dir = std::env::temp_dir().join(format!("faucet-ops-release-compat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let short = LockScript::short_address(&[0x42; 20]);
        let long = faucet::pudge_cwbtc::pudge_address_of_lock(
            &ledger_key_test_lock(&short),
        );

        // Both pre-upgrade short-address evidence and new long-address evidence
        // share the single pre-upgrade ledger file keyed by `short`.
        claim_pending(&dir, &short, "old-ev", "0x01", &["aa:0".into()]).unwrap();
        claim_pending(&dir, &short, "new-ev", "0x02", &["bb:0".into()]).unwrap();
        for (tag, addr) in [("old-ev", &short), ("new-ev", &long)] {
            save_evidence_new(&dir, &TxEvidence {
                tag: tag.into(),
                kind: "split".into(),
                asset: "ckb".into(),
                network: "ckb_testnet".into(),
                rpc: "http://127.0.0.1:1".into(),
                wallet_address: addr.clone(),
                destination_address: None,
                inputs: vec![],
                outputs: vec![],
                fee_shannons: 0,
                tx_hash: "0x00".into(),
                tx_hex: "0x".into(),
                created_at_unix: 0,
                sent: true,
                sent_at_unix: Some(0),
                last_status: None,
            }).unwrap();
        }

        let cli = Cli {
            cmd: Cmd::Release { tag: "old-ev".into(), confirm: true },
            rpc: "http://127.0.0.1:1".into(),
            indexer: "http://127.0.0.1:1".into(),
            min_confirmations: 4,
            db: None,
            sender_paused_ack: false,
            cell_dep_file: None,
            evidence_dir: dir.clone(),
        };
        cmd_release(&cli, "old-ev", true).unwrap();
        assert_eq!(pending_count(&dir, &short), 1);
        assert!(assert_claimed_locked(&dir, &short, "new-ev", "0x02", &["bb:0".into()]).is_ok());

        cmd_release(&cli, "new-ev", true).unwrap();
        assert_eq!(pending_count(&dir, &short), 0, "new long-address evidence must release entries in legacy ledger");
        fs::remove_dir_all(&dir).unwrap();
    }

    fn ledger_key_test_lock(short: &str) -> Script {
        let parsed = parse_pudge_address(short).unwrap();
        let hash_type = ScriptHashType::try_from(parsed.hash_type).unwrap();
        Script::new_builder()
            .code_hash(Byte32::from_slice(&parsed.code_hash).unwrap())
            .hash_type(<ScriptHashType as Into<ckb_types::packed::Byte>>::into(hash_type))
            .args(Bytes::from(parsed.args).pack())
            .build()
    }
}
