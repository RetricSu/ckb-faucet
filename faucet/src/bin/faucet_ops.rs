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
//! - `replenish`: external-funding replenishment / pre-splitting. Spend cells
//!   of an EXTERNAL source funding wallet (`--secrets`) in ONE transaction
//!   producing N exact target outputs to `--to` (target hot wallet lock)
//!   plus change back to the source wallet. `--asset ckb` sends plain CKB
//!   cells (>=61 CKB); `--asset cwbtc` sends fixed Pudge cWBTC xUDT cells
//!   (`--count`/`--token-amount` in cWBTC + `--cell-capacity` in CKB, >=146 CKB),
//!   with token change (>=146 CKB) and plain CKB change (>=61 CKB) both back
//!   to the source wallet. Never touches hot-wallet private keys and never
//!   requires sender pause or `--sender-paused-ack` (disjoint lock).
//! - `status` / `resend`: track or replay a persisted transaction by tag.
//!   `resend` of a `replenish` tag likewise needs no `--sender-paused-ack`.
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
    about = "Pudge faucet hot-wallet maintenance CLI: split UTXOs / sweep test funds / replenish from external funding wallet (dry-run by default)",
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
    /// Confirm the sender is paused and drained (required for split/sweep
    /// --send and their resend; NOT used by replenish / replenish resend).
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
    /// Replenish (or pre-split stock for) a target hot wallet from an EXTERNAL
    /// funding wallet in ONE tx: `--asset ckb` sends N plain CKB outputs
    /// (`--outputs` or `--count --amount`, unit CKB); `--asset cwbtc` sends N
    /// fixed Pudge cWBTC token cells (`--count N --token-amount T` where T is
    /// token quantity in cWBTC, plus `--cell-capacity C` where C is CKB capacity
    /// per cell in CKB, >=146 CKB). Change (token change >=146 CKB / plain CKB
    /// change >=61 CKB) goes ONLY back to the funding wallet. Signs ONLY with
    /// `--secrets`; no hot-wallet keys, sender pause or `--sender-paused-ack`.
    Replenish {
        /// 0600 JSON key file of the EXTERNAL source funding wallet.
        /// JSON: {"private_key": "0x<64-hex>", "address": "ckt1..." or ""}
        /// ("address" key must exist, value may be ""; not an encrypted keystore).
        #[arg(long)]
        secrets: PathBuf,
        /// Target hot wallet Pudge address (`ckt1...`), or a 0600 JSON key
        /// file whose address is used (passing the `ckt1` string avoids
        /// placing any hot-wallet key file on this machine).
        #[arg(long)]
        to: String,
        /// Asset: `ckb` (plain CKB outputs; also fills plain CKB capacity of
        /// a cWBTC hot wallet) or `cwbtc` (fixed Pudge cWBTC token cells,
        /// needs `--count N --token-amount T --cell-capacity C`).
        #[arg(long, value_enum, default_value_t = AssetArg::Ckb)]
        asset: AssetArg,
        /// Immutable evidence tag (refuses to overwrite an existing one).
        #[arg(long)]
        tag: String,
        /// [--asset ckb ONLY] Output capacities in CKB, comma-separated
        /// (each >= 61 CKB). Not token amounts; conflicts with cwbtc params.
        #[arg(
            long,
            value_delimiter = ',',
            conflicts_with_all = ["count", "amount", "token_amount", "cell_capacity"]
        )]
        outputs: Vec<String>,
        /// Number of identical target outputs/cells (1..=1000). With --asset
        /// ckb: pair with `--amount`. With --asset cwbtc: pair with
        /// `--token-amount` and `--cell-capacity`.
        #[arg(long, conflicts_with = "outputs")]
        count: Option<usize>,
        /// [--asset ckb ONLY] Plain CKB capacity per output in CKB when using
        /// `--count` (e.g. 30062). Not used for cwbtc.
        #[arg(long, conflicts_with = "outputs")]
        amount: Option<String>,
        /// [--asset cwbtc ONLY] Token quantity per cell in cWBTC (NOT CKB),
        /// exact decimal with up to 8 decimals, > 0 (e.g. 100 or 100.5).
        /// Requires `--count` and `--cell-capacity`.
        #[arg(long, value_name = "CWBTC", conflicts_with_all = ["outputs", "amount"])]
        token_amount: Option<String>,
        /// [--asset cwbtc ONLY] CKB occupied capacity carried by EACH target
        /// token cell, in CKB (NOT cWBTC amount), >= 146 CKB (e.g. 200).
        /// Requires `--count` and `--token-amount`.
        #[arg(long, value_name = "CKB", conflicts_with_all = ["outputs", "amount"])]
        cell_capacity: Option<String>,
        /// Hard cap on the tx fee (CKB).
        #[arg(long, default_value = "0.01")]
        max_fee_ckb: String,
        /// Extra hot-wallet address(es) forbidden as funding source
        /// (repeatable; protects hot wallets even when their key files are
        /// not on this machine). Mounted container hot-wallet keys under
        /// /run/secrets and FAUCET_PUDGE_SECRETS paths are auto-protected.
        #[arg(long = "protect-address")]
        protect_addresses: Vec<String>,
        /// Persist the signed tx and broadcast it. Without this flag: dry-run.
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

/// Plan an external-funding CKB replenish: N exact-capacity plain outputs to
/// `dest_lock` (`destination = true`) plus a trailing plain change output back
/// to the source funding wallet (`destination = false`, capacity filled at
/// assemble time with `Σinputs - Σspecs - fee`, fee always taken from change).
/// Change below 61 CKB (after the provisional fee) is REFUSED (never merged
/// into the specified outputs and never left as sub-minimum dust).
fn plan_replenish_ckb(
    input_capacity: u64,
    specs_shannons: &[u64],
) -> Result<Vec<PlannedOutput>, String> {
    if specs_shannons.is_empty() {
        return Err("replenish 至少需要一个指定面额输出（--outputs 或 --count/--amount）".into());
    }
    let mut outs: Vec<PlannedOutput> = Vec::with_capacity(specs_shannons.len() + 1);
    let mut sum: u64 = 0;
    for (i, cap) in specs_shannons.iter().enumerate() {
        if *cap < MIN_OCCUPIED_CAPACITY {
            return Err(format!(
                "输出 {} 面额低于普通 CKB 最低容量 61 CKB（{} shannons）",
                i + 1,
                MIN_OCCUPIED_CAPACITY
            ));
        }
        sum = sum.checked_add(*cap).ok_or("输出面额之和溢出")?;
        outs.push(PlannedOutput { capacity: *cap, token_base: None, destination: true });
    }
    let change = input_capacity
        .saturating_sub(sum.checked_add(PROVISIONAL_FEE_SHANNONS).ok_or("容量计算溢出")?);
    if change < MIN_OCCUPIED_CAPACITY {
        return Err(format!(
            "选中的出资输入总容量 {} shannons 不足以在支付面额合计 {} shannons 后留下 ≥61 CKB 找零（含预置手续费 {} shannons）；已拒绝低于 61 CKB 的找零",
            input_capacity, sum, PROVISIONAL_FEE_SHANNONS
        ));
    }
    outs.push(PlannedOutput { capacity: 0, token_base: None, destination: false });
    Ok(outs)
}

/// Deterministic plain-CKB coin selection for replenish: largest capacity
/// first (fewest inputs -> smallest tx and fee), ties broken by outpoint id.
/// Accumulates until the inputs can cover all specified outputs plus a ≥61 CKB
/// change output plus the provisional fee; refuses if the spendable pool is
/// too small. Callers pre-filter by confirmation, `--db` and `.pending`.
fn select_plain_inputs(
    candidates: &[&RawCell],
    specs_shannons: &[u64],
) -> Result<Vec<RawCell>, String> {
    // Reuse planner spec validation (non-empty, per-output ≥61 CKB, sum overflow)
    // before touching candidate selection.
    let spec_sum: u64 = specs_shannons.iter().try_fold(0u64, |acc, c| {
        if *c < MIN_OCCUPIED_CAPACITY {
            return Err(format!("输出面额 {c} shannons 低于最低容量 61 CKB"));
        }
        acc.checked_add(*c).ok_or_else(|| "输出面额之和溢出".to_string())
    })?;
    if specs_shannons.is_empty() {
        return Err("replenish 至少需要一个指定面额输出".into());
    }
    let required = spec_sum
        .checked_add(MIN_OCCUPIED_CAPACITY)
        .and_then(|v| v.checked_add(PROVISIONAL_FEE_SHANNONS))
        .ok_or("容量计算溢出")?;

    let mut sorted: Vec<&RawCell> = candidates.to_vec();
    sorted.sort_by_cached_key(|c| (std::cmp::Reverse(c.capacity), c.id()));
    let mut chosen: Vec<RawCell> = Vec::new();
    let mut acc: u64 = 0;
    for c in sorted {
        if acc >= required {
            break;
        }
        acc = acc.checked_add(c.capacity).ok_or("输入容量累加溢出")?;
        chosen.push(c.clone());
    }
    if acc < required {
        return Err(format!(
            "出资钱包可用普通 CKB 输入总容量 {} shannons 不足以完成补仓（面额合计 {} shannons + ≥61 CKB 找零 + 预置手续费 ≈ 至少需 {} shannons）；请调小 --outputs 面额、检查 --min-confirmations / --db / .pending 占用，或先向出资钱包补资",
            acc, spec_sum, required
        ));
    }
    Ok(chosen)
}

/// Pure end-to-end CKB replenish input selection + plan sizing: coarse
/// largest-first selection (`select_plain_inputs`) refined by exact `finalize`
/// (real weight fee, real `max_fee` cap and actual per-lock occupied minima).
/// If the provisional fee (600 shannons) was smaller than the exact fee, more
/// unselected pool cells (same deterministic order) are pulled in until the
/// change still covers its occupied minimum. Fee-cap errors fail fast (adding
/// inputs never lowers fee).
#[allow(clippy::too_many_arguments)]
fn choose_replenish_plan(
    candidates: &[&RawCell],
    specs_shannons: &[u64],
    self_lock: &Script,
    dest_lock: &Script,
    sighash_dep: &CellDep,
    max_fee: u64,
) -> Result<(Vec<RawCell>, Vec<PlannedOutput>), String> {
    let mut chosen = select_plain_inputs(candidates, specs_shannons)?;
    let mut input_cap: u64 = chosen.iter().map(|c| c.capacity).sum();
    let mut planned = plan_replenish_ckb(input_cap, specs_shannons)?;
    match finalize_detail(
        &chosen, &planned, self_lock, dest_lock, false, sighash_dep, max_fee,
    ) {
        Ok(_) => return Ok((chosen, planned)),
        Err(e) if e.change_below_occupied => {
            // Exact fee exceeded provisional budget on change; try more inputs.
        }
        Err(e) => return Err(e.message),
    }

    let chosen_ids: HashSet<String> = chosen.iter().map(|c| c.id()).collect();
    let mut extra: Vec<&RawCell> = candidates
        .iter()
        .copied()
        .filter(|c| !chosen_ids.contains(&c.id()))
        .collect();
    extra.sort_by_cached_key(|c| (std::cmp::Reverse(c.capacity), c.id()));

    let mut last_err: Option<String> = None;
    for c in extra {
        input_cap = input_cap.checked_add(c.capacity).ok_or("输入容量累加溢出")?;
        chosen.push(c.clone());
        planned = plan_replenish_ckb(input_cap, specs_shannons)?;
        match finalize_detail(
            &chosen, &planned, self_lock, dest_lock, false, sighash_dep, max_fee,
        ) {
            Ok(_) => return Ok((chosen, planned)),
            Err(e) if e.change_below_occupied => last_err = Some(e.message),
            Err(e) => return Err(e.message),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        "扣除精确手续费后找零仍低于最低占用容量；请补充出资钱包普通 CKB 输入或调整面额".into()
    }))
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

/// Post-build invariants for a CKB replenish, checked against the EXACT final
/// outputs (after the fee was deducted from the trailing change output):
/// every planned destination output keeps its exact specified capacity and
/// points to `dest_lock`; there is exactly ONE change output at the tail back
/// to `self_lock` with capacity ≥ 61 CKB; no token cells are involved; and
/// `Σinputs == Σoutputs + fee`.
fn validate_replenish_ckb(
    inputs: &[RawCell],
    final_outputs: &[PlannedOutput],
    planned: &[PlannedOutput],
    fee: u64,
) -> Result<(), String> {
    if planned.len() < 2 || final_outputs.len() != planned.len() {
        return Err("replenish 输出数量结构非法（应为 N 个目标输出 + 1 个找零输出）".into());
    }
    let last = final_outputs.len() - 1;
    for i in 0..last {
        let o = &final_outputs[i];
        if !o.destination || o.token_base.is_some() || o.capacity != planned[i].capacity {
            return Err(format!(
                "replenish 输出 {} 与指定目标面额不符: {:?} vs planned {:?}",
                i + 1, o, planned[i]
            ));
        }
    }
    let change = &final_outputs[last];
    if change.destination || change.token_base.is_some() || change.capacity < MIN_OCCUPIED_CAPACITY {
        return Err(format!(
            "replenish 找零必须回到出资钱包且不低于 61 CKB（实际 {} shannons, destination={}）",
            change.capacity, change.destination
        ));
    }
    let in_tok: u128 = inputs.iter().filter_map(|c| c.token_base()).sum();
    if in_tok != 0 || inputs.iter().any(|c| !c.is_plain_ckb()) {
        return Err("replenish --asset ckb 只能花费普通 CKB 输入（无 type、空 data）".into());
    }
    let in_cap: u64 = inputs
        .iter()
        .try_fold(0u64, |acc, c| acc.checked_add(c.capacity))
        .ok_or("输入容量求和溢出")?;
    let out_cap: u64 = final_outputs
        .iter()
        .try_fold(0u64, |acc, o| acc.checked_add(o.capacity))
        .ok_or("输出容量求和溢出")?;
    if out_cap.checked_add(fee) != Some(in_cap) {
        return Err(format!("容量不守恒: 输入 {in_cap} != 输出 {out_cap} + 手续费 {fee}"));
    }
    Ok(())
}

/// Post-build invariants for a cWBTC token replenish, checked against the
/// EXACT final outputs (after the exact fee was deducted from the trailing
/// plain-CKB change output):
/// - first N outputs go to `dest_lock` (`destination = true`), each carrying
///   the exact planned token amount (`> 0`) and exact planned CKB capacity
///   (`>= 146 CKB` minimum occupied floor, and `finalize` already checked
///   the exact per-lock occupied capacity);
/// - optionally one token-change output back to self (`token_base > 0`,
///   capacity >= 146 CKB), then exactly ONE trailing plain-CKB change output
///   back to self (`token_base = None`, capacity >= 61 CKB); no other change
///   shapes or sub-minimum dust outputs are allowed;
/// - every input is either a fixed Pudge cWBTC token cell (16B data) or a
///   plain CKB cell (no type, empty data);
/// - token conservation `Σin_tok == Σout_tok` and capacity conservation
///   `Σin_cap == Σout_cap + fee` with `0 < fee <= max_fee`.
fn validate_replenish_cwbtc(
    inputs: &[RawCell],
    final_outputs: &[PlannedOutput],
    planned: &[PlannedOutput],
    fee: u64,
    max_fee: u64,
) -> Result<(), String> {
    if planned.len() < 2 || final_outputs.len() != planned.len() {
        return Err("replenish --asset cwbtc 输出结构非法（应为 N 个代币目标 + 可选代币找零 + 1 个普通 CKB 找零）".into());
    }
    let n = planned.iter().take_while(|p| p.destination).count();
    if n == 0 || n + 1 > final_outputs.len() || final_outputs[n..].iter().any(|o| o.destination) {
        return Err("replenish --asset cwbtc 目标输出数量/方向结构非法".into());
    }
    let change_len = final_outputs.len() - n;
    if change_len != 1 && change_len != 2 {
        return Err("replenish --asset cwbtc 只允许至多 1 枚代币找零 + 1 枚普通 CKB 找零".into());
    }
    for i in 0..n {
        let o = &final_outputs[i];
        let p = &planned[i];
        if o.token_base != p.token_base
            || o.capacity != p.capacity
            || o.token_base.unwrap_or(0) == 0
            || o.capacity < CWBTC_MIN_TOKEN_CHANGE
        {
            return Err(format!(
                "cWBTC 目标输出 {} 代币面额或 CKB 容量与计划不符/低于最小占用: {:?} vs planned {:?}",
                i + 1, o, p
            ));
        }
    }
    if change_len == 2 {
        let tc = &final_outputs[n];
        let ptc = &planned[n];
        if tc.token_base != ptc.token_base
            || tc.capacity != ptc.capacity
            || tc.token_base.unwrap_or(0) == 0
            || tc.capacity < CWBTC_MIN_TOKEN_CHANGE
        {
            return Err(format!(
                "cWBTC 代币找零必须回到出资钱包、数量>0 且容量 ≥146 CKB（实际 {:?}）",
                tc
            ));
        }
    }
    let last = final_outputs.len() - 1;
    let change = &final_outputs[last];
    if change.destination || change.token_base.is_some() || change.capacity < MIN_OCCUPIED_CAPACITY {
        return Err(format!(
            "cWBTC replenish 普通 CKB 找零必须最后且回到出资钱包、不低于 61 CKB（实际 {} shannons, destination={}, token={:?}）",
            change.capacity, change.destination, change.token_base
        ));
    }

    let mut in_tok: u128 = 0;
    let mut in_cap: u64 = 0;
    for c in inputs {
        if c.is_cwbtc_token() {
            in_tok = in_tok.checked_add(c.token_base().unwrap_or(0)).ok_or("输入代币求和溢出")?;
        } else if c.is_plain_ckb() {
            // plain capacity cell, no token
        } else {
            return Err(format!("cWBTC replenish 输入 {} 既非合法 Pudge cWBTC 代币 cell 也非普通 CKB cell", c.id()));
        }
        in_cap = in_cap.checked_add(c.capacity).ok_or("输入容量求和溢出")?;
    }
    let mut out_tok: u128 = 0;
    let mut out_cap: u64 = 0;
    for o in final_outputs {
        out_tok = out_tok.checked_add(o.token_base.unwrap_or(0)).ok_or("输出代币求和溢出")?;
        out_cap = out_cap.checked_add(o.capacity).ok_or("输出容量求和溢出")?;
    }
    if in_tok != out_tok || in_tok == 0 {
        return Err(format!("cWBTC 代币不守恒: 输入 {in_tok} base != 输出 {out_tok} base（禁止增发/烧毁）"));
    }
    if fee == 0 || fee > max_fee || out_cap.checked_add(fee) != Some(in_cap) {
        return Err(format!("cWBTC replenish 容量/手续费不守恒或超上限: 输入容量 {in_cap} != 输出容量 {out_cap} + 手续费 {fee}（上限 {max_fee}）"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReplenishSpec {
    Ckb(Vec<u64>),
    Cwbtc { token_base: u64, cell_capacity: u64, count: usize },
}

/// Pure CLI denomination parser for `replenish`, keeping CKB capacity units
/// and cWBTC token units strictly separated and mutually non-misusable.
fn parse_replenish_spec(
    asset: AssetArg,
    outputs: &[String],
    count: Option<usize>,
    amount: Option<&str>,
    token_amount: Option<&str>,
    cell_capacity: Option<&str>,
) -> Result<ReplenishSpec, String> {
    match asset {
        AssetArg::Ckb => {
            if token_amount.is_some() || cell_capacity.is_some() {
                return Err("--token-amount / --cell-capacity 仅用于 --asset cwbtc；--asset ckb 请用 --outputs 或 --count + --amount（单位 CKB）".into());
            }
            let specs: Vec<u64> = match (outputs.is_empty(), count, amount) {
                (false, None, None) => outputs.iter().map(|s| parse_ckb(s)).collect::<Result<_, _>>()?,
                (true, Some(n), Some(amt)) => {
                    if !(1..=1000).contains(&n) {
                        return Err(format!("--count 必须在 1..=1000 之间，收到 {n}"));
                    }
                    let cap = parse_ckb(amt)?;
                    vec![cap; n]
                }
                _ => {
                    return Err("请用 --outputs a,b,... 或 --count N --amount X 指定补仓面额（二者互斥，--count 与 --amount 必须同时给出）".into());
                }
            };
            Ok(ReplenishSpec::Ckb(specs))
        }
        AssetArg::Cwbtc => {
            if !outputs.is_empty() || amount.is_some() {
                return Err("--asset cwbtc 不使用 --outputs / --amount（CKB 面额参数）；请用 --count N --token-amount T（单位 cWBTC）--cell-capacity C（单位 CKB）".into());
            }
            let n = count.ok_or("--asset cwbtc 必须显式给出 --count N（1..=1000 枚代币 cell）")?;
            if !(1..=1000).contains(&n) {
                return Err(format!("--count 必须在 1..=1000 之间，收到 {n}"));
            }
            let t = token_amount.ok_or("--asset cwbtc 缺少 --token-amount（每枚代币数量，单位 cWBTC，不是 CKB）")?;
            let c = cell_capacity.ok_or("--asset cwbtc 缺少 --cell-capacity（每枚代币 cell 的 CKB 容量，单位 CKB，≥146 CKB）")?;
            let token_base = parse_cwbtc(t)?;
            let cell_cap = parse_ckb(c)?;
            if cell_cap < CWBTC_MIN_TOKEN_CHANGE {
                return Err(format!("--cell-capacity 低于 cWBTC 代币 cell 最小占用 146 CKB（{} shannons）: {c}", CWBTC_MIN_TOKEN_CHANGE));
            }
            // Pre-check u64 capacity sum for N outputs (finalize checks again).
            cell_cap.checked_mul(n as u64).ok_or("目标 cWBTC 输出总 CKB 容量溢出 u64")?;
            Ok(ReplenishSpec::Cwbtc { token_base, cell_capacity: cell_cap, count: n })
        }
    }
}

fn occupied_shannons_for(lock: &Script, token: bool) -> Result<u64, String> {
    let mut ob = CellOutput::new_builder()
        .lock(lock.clone())
        .capacity(Capacity::shannons(0).pack());
    let data_len = if token {
        ob = ob.type_(Some(cwbtc_type_script()).pack());
        16
    } else {
        0
    };
    ob.build()
        .occupied_capacity(Capacity::bytes(data_len).map_err(|e| e.to_string())?)
        .map(|c| c.as_u64())
        .map_err(|e| e.to_string())
}

fn build_cwbtc_planned(
    token_base: u64,
    cell_capacity: u64,
    count: usize,
    token_change_base: u128,
    token_change_cap: u64,
) -> Vec<PlannedOutput> {
    let mut out = Vec::with_capacity(count + 2);
    for _ in 0..count {
        out.push(PlannedOutput { capacity: cell_capacity, token_base: Some(token_base as u128), destination: true });
    }
    if token_change_base > 0 {
        out.push(PlannedOutput { capacity: token_change_cap, token_base: Some(token_change_base), destination: false });
    }
    out.push(PlannedOutput { capacity: 0, token_base: None, destination: false });
    out
}

/// Deterministic cWBTC replenish selection + sizing:
/// - token inputs: only fixed Pudge cWBTC cells with token amount > 0, sorted
///   by (token_base desc, capacity desc, outpoint id asc), minimal prefix
///   reaching `N * token_base` (largest-first = fewest token inputs);
/// - token change (iff `in_tok > out_tok`): back to `self_lock` with exact
///   residual token amount and fixed capacity `max(min_token_change_cap,
///   token_in_cap - out_tok_cap)`; when `in_tok == out_tok` no token change
///   output is emitted (surplus token-cell capacity flows to plain change);
/// - plain inputs: only plain CKB cells, sorted (capacity desc, id asc),
///   minimal prefix covering `out_tok_cap + token_change_cap +
///   min_plain_change_cap - token_in_cap + provisional fee` (plain inputs
///   supply any capacity top-up and pay the fee); refined by exact
///   `finalize_detail` fee sizing (pulls more plain inputs ONLY on trailing
///   plain-change shortfall; destination shortfall / fee-cap fail fast).
#[allow(clippy::too_many_arguments)]
fn choose_replenish_cwbtc_plan(
    token_candidates: &[&RawCell],
    plain_candidates: &[&RawCell],
    token_base: u64,
    cell_capacity: u64,
    count: usize,
    self_lock: &Script,
    dest_lock: &Script,
    sighash_dep: &CellDep,
    max_fee: u64,
) -> Result<(Vec<RawCell>, Vec<PlannedOutput>), String> {
    if token_base == 0 || !(1..=1000).contains(&count) || cell_capacity < CWBTC_MIN_TOKEN_CHANGE {
        return Err("cWBTC replenish 面额/枚数/容量参数非法（代币数量>0、1..=1000 枚、每枚容量 ≥146 CKB）".into());
    }
    let out_tok = (token_base as u128)
        .checked_mul(count as u128)
        .ok_or("目标代币总量溢出")?;
    let out_tok_cap = cell_capacity
        .checked_mul(count as u64)
        .ok_or("目标代币输出容量之和溢出")?;

    let mut tokens: Vec<&RawCell> = token_candidates
        .iter()
        .copied()
        .filter(|c| c.is_cwbtc_token() && c.token_base().unwrap_or(0) > 0)
        .collect();
    tokens.sort_by_cached_key(|c| (std::cmp::Reverse(c.token_base().unwrap_or(0)), std::cmp::Reverse(c.capacity), c.id()));

    let mut chosen_tokens: Vec<RawCell> = Vec::new();
    let mut in_tok: u128 = 0;
    let mut token_in_cap: u64 = 0;
    for c in tokens {
        if in_tok >= out_tok {
            break;
        }
        in_tok = in_tok.checked_add(c.token_base().unwrap_or(0)).ok_or("输入代币累加溢出")?;
        token_in_cap = token_in_cap.checked_add(c.capacity).ok_or("输入代币 cell 容量累加溢出")?;
        chosen_tokens.push(c.clone());
    }
    if in_tok < out_tok {
        return Err(format!(
            "cWBTC 代币不足：出资钱包可用 cWBTC 代币合计 {} base（{:.8} cWBTC），不足以支付目标 {} 枚 × {} base（合计 {} base）；请检查 --min-confirmations / --db / .pending 占用或先向出资钱包补币",
            in_tok,
            in_tok as f64 / 1e8,
            count,
            token_base,
            out_tok
        ));
    }

    let token_change_base = in_tok - out_tok;
    let min_token_change_cap = CWBTC_MIN_TOKEN_CHANGE.max(occupied_shannons_for(self_lock, true)?);
    let min_plain_change_cap = MIN_OCCUPIED_CAPACITY.max(occupied_shannons_for(self_lock, false)?);
    let token_change_cap = if token_change_base > 0 {
        min_token_change_cap.max(token_in_cap.saturating_sub(out_tok_cap))
    } else {
        0
    };

    let mut plain_sorted: Vec<&RawCell> = plain_candidates
        .iter()
        .copied()
        .filter(|c| c.is_plain_ckb())
        .collect();
    plain_sorted.sort_by_cached_key(|c| (std::cmp::Reverse(c.capacity), c.id()));

    // Plain inputs must leave: min_plain_change_cap + token capacity top-up
    // (out_tok_cap + token_change_cap - token_in_cap) + provisional fee.
    let token_cap_topup = out_tok_cap
        .checked_add(token_change_cap)
        .ok_or("容量计算溢出")?
        .saturating_sub(token_in_cap);
    let required_plain = min_plain_change_cap
        .checked_add(token_cap_topup)
        .and_then(|v| v.checked_add(PROVISIONAL_FEE_SHANNONS))
        .ok_or("普通 CKB 容量需求计算溢出")?;

    let mut chosen_plain: Vec<RawCell> = Vec::new();
    let mut plain_in_cap: u64 = 0;
    for c in &plain_sorted {
        if plain_in_cap >= required_plain {
            break;
        }
        plain_in_cap = plain_in_cap.checked_add(c.capacity).ok_or("输入容量累加溢出")?;
        chosen_plain.push((*c).clone());
    }
    if plain_in_cap < required_plain {
        return Err(format!(
            "普通 CKB 容量不足，不足以完成补仓：出资钱包可用普通 CKB 合计 {plain_in_cap} shannons，覆盖目标容量/找零缺口与手续费至少需 {required_plain} shannons（代币输入自带容量 {token_in_cap} shannons，目标输出容量 {out_tok_cap} shannons）"
        ));
    }

    let chosen_plain_len = chosen_plain.len();
    let mut all_inputs = chosen_tokens;
    all_inputs.extend(chosen_plain);
    let planned = build_cwbtc_planned(token_base, cell_capacity, count, token_change_base, token_change_cap);
    let mut next_plain_idx = chosen_plain_len;

    loop {
        match finalize_detail(&all_inputs, &planned, self_lock, dest_lock, true, sighash_dep, max_fee) {
            Ok(built) => {
                validate_replenish_cwbtc(&all_inputs, &built.final_outputs, &planned, built.fee, max_fee)?;
                return Ok((all_inputs, planned));
            }
            Err(e) if e.change_below_occupied => {
                // Trailing plain-CKB change below occupied after exact fee:
                // pull next unselected plain input (deterministic order).
                let Some(c) = plain_sorted.get(next_plain_idx) else {
                    return Err(format!("{}；且普通 CKB 候选池已耗尽", e.message));
                };
                next_plain_idx += 1;
                all_inputs.push((**c).clone());
            }
            Err(e) => return Err(e.message),
        }
    }
}

// ---------------------------------------------------------------------------
// Chain access
// ---------------------------------------------------------------------------

fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

/// Shared exact 8-decimal plain-notation parser to integer base units.
/// Rejects empty/non-digit/`+`/`-` signs, >8 fractional digits, multiple dots,
/// scientific notation, zero, overflow of u64, and `total > max_base`.
fn parse_exact_8dec_base(s: &str, max_base: u64, unit_label: &str) -> Result<u64, String> {
    let t = s.trim();
    let bad = || format!("无效 {unit_label} 数值（需为普通十进制、最多 8 位小数，不支持科学计数法）: {s}");
    if t.is_empty() || t.starts_with('-') || t.starts_with('+') {
        return Err(format!("{unit_label} 数值格式或范围非法: {s}"));
    }
    let (int_part, frac_part) = match t.split_once('.') {
        Some((i, f)) if !f.contains('.') => (i, f),
        None => (t, ""),
        _ => return Err(bad()),
    };
    if (int_part.is_empty() && frac_part.is_empty()) || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    if !frac_part.bytes().all(|b| b.is_ascii_digit()) || frac_part.len() > 8 {
        return Err(bad());
    }
    let whole: u64 = if int_part.is_empty() { 0 } else { int_part.parse().map_err(|_| bad())? };
    let mut frac: u64 = if frac_part.is_empty() { 0 } else { frac_part.parse().map_err(|_| bad())? };
    for _ in frac_part.len()..8 {
        frac *= 10;
    }
    let total = whole
        .checked_mul(CKB_SHANNONS)
        .and_then(|v| v.checked_add(frac))
        .ok_or_else(|| format!("{unit_label} 数值超出 u64 范围: {s}"))?;
    if total == 0 || total > max_base {
        return Err(format!("{unit_label} 数值超出允许范围 (0, {max_base}] base: {s}"));
    }
    Ok(total)
}

/// Exact decimal CKB -> shannons (up to 8 decimals, <= 100,000,000 CKB).
fn parse_ckb(s: &str) -> Result<u64, String> {
    const MAX_CKB_SHANNONS: u64 = 100_000_000 * CKB_SHANNONS;
    parse_exact_8dec_base(s, MAX_CKB_SHANNONS, "CKB 金额").map_err(|_| format!("无效或超范围 CKB 金额（需在 (0, 100000000] CKB 内、最多 8 位小数且不支持科学计数法）: {s}"))
}

/// Exact decimal cWBTC -> integer base units (`1 cWBTC = 100_000_000 base`,
/// max 8 decimals, >0, base units must fit in u64).
fn parse_cwbtc(s: &str) -> Result<u64, String> {
    parse_exact_8dec_base(s, u64::MAX, "cWBTC 代币数量")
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

struct FinalizeFailure {
    message: String,
    /// True ONLY when the trailing change output (last output) is below its
    /// occupied minimum — i.e. adding more input capacity can fix it (a
    /// destination output shortfall cannot be fixed by adding inputs).
    change_below_occupied: bool,
}

impl From<String> for FinalizeFailure {
    fn from(message: String) -> Self {
        Self { message, change_below_occupied: false }
    }
}

impl From<&str> for FinalizeFailure {
    fn from(message: &str) -> Self {
        Self::from(message.to_string())
    }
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
    finalize_detail(inputs, planned, self_lock, dest_lock, cwbtc, sighash_dep, max_fee)
        .map_err(|e| e.message)
}

#[allow(clippy::too_many_arguments)]
fn finalize_detail(
    inputs: &[RawCell],
    planned: &[PlannedOutput],
    self_lock: &Script,
    dest_lock: &Script,
    cwbtc: bool,
    sighash_dep: &CellDep,
    max_fee: u64,
) -> Result<BuiltTx, FinalizeFailure> {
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
        return Err(FinalizeFailure::from(format!(
            "计算手续费 {fee} shannons 超过上限 {max_fee}；已中止，未广播"
        )));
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
            return Err(FinalizeFailure {
                message: format!(
                    "输出 {} 容量 {} shannons 低于实际占用 {}（扣除精确手续费后）；已中止",
                    i + 1,
                    p.capacity,
                    occupied.as_u64()
                ),
                change_below_occupied: i == last && !p.destination,
            });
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
    /// Command kind (`split` / `sweep` / `replenish`) that claimed the input.
    /// Missing in pre-upgrade ledgers (`None`): `resend` must then require
    /// `--sender-paused-ack` (fail closed, never infer replenish from evidence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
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
    kind: &str,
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
            PendingEntry {
                tag: tag.into(),
                tx_hash: tx_hash.into(),
                updated_at_unix: now_unix(),
                kind: Some(kind.to_string()),
            },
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
        claim_locked(dir, wallet_address, tag, tx_hash, "split", ids)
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
            Some(e) if e.tag == tag && e.tx_hash.eq_ignore_ascii_case(tx_hash) => {}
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

fn assert_no_ack_replay_allowed(
    dir: &Path,
    wallet_address: &str,
    tag: &str,
    tx_hash: &str,
    ids: &[String],
) -> Result<(), String> {
    assert_claimed_locked(dir, wallet_address, tag, tx_hash, ids)?;
    let pending = load_pending_strict(dir, wallet_address)?;
    for id in ids {
        match pending.get(id) {
            Some(e) if e.kind.as_deref() == Some("replenish") => {}
            Some(e) => {
                return Err(format!(
                    "输入 {id} 台账认领类型为 {:?}（非 replenish），拒绝免 --sender-paused-ack 重播",
                    e.kind
                ));
            }
            None => return Err(format!("输入 {id} 台账认领缺失，拒绝重播")),
        }
    }
    Ok(())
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

/// `status` Committed cleanup: under ONE wallet lock, remove ONLY entries
/// belonging to `tag` whose input outpoint is actually an input of the
/// verified transaction AND whose recorded `tx_hash` equals `tx_hash`.
/// Any ledger entry for `tag` that disagrees aborts cleanup (fail closed)
/// instead of wiping a different transaction's claims.
fn clear_committed_claims(
    dir: &Path,
    wallet_address: &str,
    tag: &str,
    tx_hash: &str,
    ids: &[String],
) -> Result<(), String> {
    with_pending_lock(dir, wallet_address, || {
        let mut pending = load_pending_strict(dir, wallet_address)?;
        let mut to_remove = Vec::new();
        for (id, e) in &pending {
            if e.tag == tag {
                let in_tx = ids.iter().any(|x| x == id) && e.tx_hash.eq_ignore_ascii_case(tx_hash);
                if !in_tx {
                    return Err(format!(
                        "台账项 {}（tag {}）的 tx_hash {} 与证据/交易不符；拒绝自动清理占用，请人工核查",
                        id, e.tag, e.tx_hash
                    ));
                }
                to_remove.push(id.clone());
            }
        }
        if !to_remove.is_empty() {
            for id in to_remove {
                pending.remove(&id);
            }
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

/// Locks that `replenish` must NEVER spend as its source funding wallet:
/// - explicit `--protect-address` public addresses (works on external ops
///   machines that hold no hot-wallet key files);
/// - hot-wallet key files that exist at `FAUCET_PUDGE_SECRETS` /
///   `FAUCET_PUDGE_CWBTC_SECRETS` or the conventional container secret paths
///   `/run/secrets/ckb-hot.json` and `/run/secrets/cwbtc-hot.json` (both ARE
///   mounted into the ops container by compose). Only their public locks are
///   derived to FORBID spending them — never used to sign, never required to
///   exist (external machines without these files run normally).
fn protected_hot_wallet_locks(extra_addrs: &[String]) -> Result<Vec<(Script, String)>, String> {
    let mut out: Vec<(Script, String)> = Vec::new();
    for addr in extra_addrs {
        let lock = lock_from_address_str(addr)?;
        let disp = faucet::pudge_cwbtc::pudge_address_of_lock(&lock);
        out.push((lock, disp));
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for env_key in ["FAUCET_PUDGE_SECRETS", "FAUCET_PUDGE_CWBTC_SECRETS"] {
        if let Ok(v) = std::env::var(env_key) {
            // Keep raw value (server env handling does not trim file paths).
            if !v.trim().is_empty() {
                paths.push(PathBuf::from(&v));
            }
        }
    }
    paths.push(PathBuf::from("/run/secrets/ckb-hot.json"));
    paths.push(PathBuf::from("/run/secrets/cwbtc-hot.json"));
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for p in paths {
        if !seen.insert(p.clone()) {
            continue;
        }
        match fs::metadata(&p) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(format!(
                        "受保护热钱包路径 {} 不是常规文件（已按失败关闭中止）",
                        p.display()
                    ));
                }
            }
            // Skip ONLY genuine absence (external ops machines have no keys).
            // Permission errors / EACCES on parent dirs must NOT masquerade
            // as "not mounted" — fail closed.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "检查受保护热钱包路径 {} 失败（非 NotFound 错误，已按失败关闭中止）: {e}",
                    p.display()
                ))
            }
        }
        let w = load_wallet(&p)
            .map_err(|e| format!("受保护热钱包密钥 {} 读取失败（已按失败关闭中止）: {e}", p.display()))?;
        out.push((w.lock_script().clone(), w.address));
    }
    Ok(out)
}

fn destination_lock(to: &str) -> Result<(Script, String), String> {
    let to = to.trim();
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

fn is_confirmed(block_number: u64, tip: u64, min_conf: u64) -> bool {
    // Depth = tip - block_number (no overflow even if min_conf or tip is
    // u64::MAX); a block above tip is unconfirmed rather than wrapping.
    tip.checked_sub(block_number).is_some_and(|depth| depth >= min_conf)
}

fn spendable<'a>(
    cells: &'a [RawCell],
    tip: u64,
    min_conf: u64,
    occupied: &HashSet<String>,
) -> Vec<&'a RawCell> {
    cells
        .iter()
        .filter(|c| is_confirmed(c.block_number, tip, min_conf) && !occupied.contains(&c.id()))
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
        let ok = is_confirmed(c.block_number, tip, cli.min_confirmations)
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
        let tok_str = match p.token_base {
            Some(t) => format!("Some({t} base = {}.{:08} cWBTC)", t / 100_000_000, t % 100_000_000),
            None => "None（普通 CKB）".to_string(),
        };
        println!(
            "  输出{} cap={:.8} CKB token={} -> {}",
            i + 1,
            p.capacity as f64 / CKB_SHANNONS as f64,
            tok_str,
            if p.destination { "destination（目标热钱包）" } else { "self（出资钱包找零）" }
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
    require_sender_paused_ack: bool,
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
    if kind == "replenish" {
        match asset {
            AssetArg::Ckb => validate_replenish_ckb(inputs, &built.final_outputs, &planned, built.fee)?,
            AssetArg::Cwbtc => validate_replenish_cwbtc(inputs, &built.final_outputs, &planned, built.fee, max_fee)?,
        }
    } else if asset == AssetArg::Cwbtc {
        validate_sweep_cwbtc(inputs, &built.final_outputs, built.fee)?;
    }
    println!("  来源钱包（签名钱包）: {}", wallet.address);
    print_plan(kind, inputs, &built.final_outputs, dest_addr.as_deref());
    println!("  预计手续费: {} shannons ({:.8} CKB)", built.fee, built.fee as f64 / CKB_SHANNONS as f64);
    println!("  tx_hash: {}", built.tx_hash);
    if !send {
        println!("dry-run：未保存证据、未广播。确认无误后加 --send 执行。");
        return Ok(());
    }
    valid_tag(tag)?;
    if require_sender_paused_ack && !cli.sender_paused_ack {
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
        claim_locked(&cli.evidence_dir, &wallet_key, tag, &built.tx_hash, kind, &cell_ids(inputs))?;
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
    if !is_confirmed(cell.block_number, tip, cli.min_confirmations) {
        return Err(format!(
            "输入确认数不足（block {} + {} > tip {}）",
            cell.block_number, cli.min_confirmations, tip
        ));
    }
    // Strict node verification (lock/capacity/type/data must match the indexer).
    verify_input_node(&gate.client, cell, wallet.lock_script())?;
    let planned = plan_split(cell.capacity, &specs)?;
    execute(cli, &gate, &wallet, "split", AssetArg::Ckb, tag, std::slice::from_ref(cell), planned, None, max_fee, send, true)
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
    execute(cli, &gate, &wallet, "sweep", asset, tag, &inputs, planned, Some((&dest_lock, dest_addr)), max_fee, send, true)
}

#[allow(clippy::too_many_arguments)]
fn cmd_replenish(
    cli: &Cli,
    secrets_path: &Path,
    to: &str,
    asset: AssetArg,
    tag: &str,
    outputs: &[String],
    count: Option<usize>,
    amount: Option<&str>,
    token_amount: Option<&str>,
    cell_capacity: Option<&str>,
    max_fee_ckb: &str,
    protect_addresses: &[String],
    send: bool,
) -> Result<(), String> {
    valid_tag(tag)?;
    let spec = parse_replenish_spec(asset, outputs, count, amount, token_amount, cell_capacity)?;
    let gate = connect_gate(cli)?;
    let wallet = load_wallet(secrets_path)?;
    let (dest_lock, dest_addr) = destination_lock(to)?;
    if dest_lock == *wallet.lock_script() {
        return Err(
            "目标地址与出资钱包 lock 相同：replenish 要求外部独立出资钱包（目标热钱包与来源钱包共用 lock 会与线上发送器竞争同一批 UTXO；原地拆分请走维护窗口内的 split）"
                .into(),
        );
    }
    // Protect online hot wallets even when source != dest: e.g. mistakenly
    // using hot wallet A as funding source to replenish hot wallet B must
    // NOT bypass sender pause (A's sender only checks input_occupancies).
    for (protected_lock, protected_addr) in protected_hot_wallet_locks(protect_addresses)? {
        if wallet.lock_script() == &protected_lock {
            return Err(format!(
                "出资钱包 lock 与受保护热钱包 {protected_addr} 相同：禁止用 replenish（免发送器暂停）路径花费热钱包 UTXO（线上发送器不会看到 CLI 的 .pending 占用，会抢同一 lock 输入）；请改用真正的外部独立出资钱包，或走维护窗口内的 split"
            ));
        }
    }
    let max_fee = parse_ckb(max_fee_ckb)?;

    let tip = indexer_tip(&gate.indexer)?;
    let all = collect_cells(&gate.indexer, wallet.lock_script(), true)?;
    // `.pending` pre-filter: never auto-select inputs already claimed by an
    // earlier unconfirmed/aborted faucet-ops tag under this evidence dir.
    // Corrupt ledger fails closed via load_pending_strict. The atomic claim
    // under WalletLock at execute time still guards against races.
    let wallet_key = ledger_wallet_key_from_lock(wallet.lock_script());
    let pending = load_pending_strict(&cli.evidence_dir, &wallet_key)?;

    let mut skip_unconf = 0usize;
    let mut skip_db = 0usize;
    let mut skip_pending = 0usize;
    let mut skip_type = 0usize;
    let mut pool_count = 0usize;
    for c in &all {
        if !is_confirmed(c.block_number, tip, cli.min_confirmations) {
            skip_unconf += 1;
        } else if gate.occupied.contains(&c.id()) {
            skip_db += 1;
        } else if pending.contains_key(&c.id()) {
            skip_pending += 1;
        } else {
            let eligible = match asset {
                AssetArg::Ckb => c.is_plain_ckb(),
                AssetArg::Cwbtc => c.is_plain_ckb() || (c.is_cwbtc_token() && c.token_base().unwrap_or(0) > 0),
            };
            if eligible {
                pool_count += 1;
            } else {
                skip_type += 1;
            }
        }
    }

    let spendable_pool: Vec<&RawCell> = spendable(&all, tip, cli.min_confirmations, &gate.occupied)
        .into_iter()
        .filter(|c| !pending.contains_key(&c.id()))
        .collect();

    let (chosen, planned) = match spec {
        ReplenishSpec::Ckb(specs) => {
            let plain: Vec<&RawCell> = spendable_pool.iter().copied().filter(|c| c.is_plain_ckb()).collect();
            choose_replenish_plan(
                &plain,
                &specs,
                wallet.lock_script(),
                &dest_lock,
                &gate.sighash_dep,
                max_fee,
            )?
        }
        ReplenishSpec::Cwbtc { token_base, cell_capacity, count } => {
            println!(
                "cWBTC 补仓规格（代币单位 cWBTC 与容量单位 CKB 分开）:\n  每枚代币数量: {}.{:08} cWBTC（{} base）\n  每枚 cell CKB 容量: {}.{:08} CKB（{} shannons，最小占用 ≥146 CKB 且按实际锁脚本复核）\n  目标枚数 N: {}",
                token_base / 100_000_000, token_base % 100_000_000, token_base,
                cell_capacity / 100_000_000, cell_capacity % 100_000_000, cell_capacity,
                count
            );
            let tokens: Vec<&RawCell> = spendable_pool
                .iter()
                .copied()
                .filter(|c| c.is_cwbtc_token() && c.token_base().unwrap_or(0) > 0)
                .collect();
            let plain: Vec<&RawCell> = spendable_pool.iter().copied().filter(|c| c.is_plain_ckb()).collect();
            choose_replenish_cwbtc_plan(
                &tokens,
                &plain,
                token_base,
                cell_capacity,
                count,
                wallet.lock_script(),
                &dest_lock,
                &gate.sighash_dep,
                max_fee,
            )?
        }
    };
    let chosen_tok_cells = chosen.iter().filter(|c| c.is_cwbtc_token()).count();
    println!(
        "选币池摘要: 索引器返回 {} 枚；跳过未确认 {} / --db 占用 {} / .pending 认领 {} / 非目标资产或零代币 {}；候选池 {} 枚；最终选中 {} 枚（代币 cell {} 枚 + 普通 CKB cell {} 枚）",
        all.len(), skip_unconf, skip_db, skip_pending, skip_type, pool_count,
        chosen.len(), chosen_tok_cells, chosen.len() - chosen_tok_cells
    );
    let chosen_refs: Vec<&RawCell> = chosen.iter().collect();
    // Fail closed: every selected input must be live on the node and match
    // the indexer on lock/capacity/type/data (checked once on the final set).
    verify_inputs(&gate.client, &chosen_refs, wallet.lock_script())?;
    execute(
        cli,
        &gate,
        &wallet,
        "replenish",
        asset,
        tag,
        &chosen,
        planned,
        Some((&dest_lock, dest_addr)),
        max_fee,
        send,
        false, // external funding lock: sender pause / ack NOT required
    )
}

/// Bind `replenish` evidence public metadata (`asset`, input outpoints,
/// per-output capacity/token_base, fee) to the decoded persisted `tx_hex`
/// before any `resend` trust decision. Note: this is a metadata-integrity
/// binding (input `capacity_shannons` comes from evidence, cross-checked for
/// fee self-consistency against `tx_hex` outputs; replay itself never trusts
/// metadata for amounts — it only broadcasts the exact `tx_hex` whose raw
/// hash matches `ev.tx_hash` and whose inputs are ledger-claimed). Legacy
/// `ckb` evidence produced by `execute` satisfies every check unchanged.
fn validate_replenish_evidence_tx_consistency(
    ev: &TxEvidence,
    tx: &ckb_types::packed::Transaction,
) -> Result<(), String> {
    if ev.asset != "ckb" && ev.asset != "cwbtc" {
        return Err(format!("replenish 证据 asset 字段非法（仅允许 ckb/cwbtc）: {:?}", ev.asset));
    }
    let raw_inputs = tx.raw().inputs();
    if ev.inputs.len() != raw_inputs.len() {
        return Err("证据 inputs 数量与存盘 tx_hex 输入数量不符（疑似篡改）".into());
    }
    let mut in_cap: u64 = 0;
    let raw_inputs: Vec<_> = tx.raw().inputs().into_iter().collect();
    for (i, e_in) in ev.inputs.iter().enumerate() {
        let actual_id = outpoint_id(&raw_inputs[i].previous_output());
        if e_in.outpoint.as_deref() != Some(actual_id.as_str()) {
            return Err(format!("证据 inputs[{i}] outpoint 与存盘 tx_hex 不符（疑似篡改）"));
        }
        in_cap = in_cap.checked_add(e_in.capacity_shannons).ok_or("证据输入容量求和溢出")?;
    }
    let raw_outputs: Vec<_> = tx.raw().outputs().into_iter().collect();
    let raw_datas: Vec<_> = tx.raw().outputs_data().into_iter().collect();
    if ev.outputs.len() != raw_outputs.len() || raw_datas.len() != raw_outputs.len() {
        return Err("证据 outputs 数量与存盘 tx_hex 输出数量不符（疑似篡改）".into());
    }
    let self_lock = lock_from_address_str(&ev.wallet_address)?;
    let dest_lock = match ev.destination_address.as_deref() {
        Some(addr) => Some(lock_from_address_str(addr)?),
        None => None,
    };
    let mut out_cap: u64 = 0;
    let mut has_token_out = false;
    for (i, (e_out, (out, data))) in ev.outputs.iter().zip(raw_outputs.iter().zip(raw_datas.iter())).enumerate() {
        let expected_lock = match e_out.lock.as_str() {
            "self" => &self_lock,
            "destination" => dest_lock.as_ref().ok_or("证据输出标记 destination 但缺少 destination_address")?,
            other => return Err(format!("证据 outputs[{i}] lock 标签非法: {other:?}")),
        };
        if out.lock() != *expected_lock {
            return Err(format!("证据 outputs[{i}] lock 归属标签与存盘 tx_hex 实际输出 lock 不符（疑似篡改）"));
        }
        let cap: u64 = out.capacity().unpack();
        let actual_tok = if out.type_().to_opt().as_ref() == Some(&cwbtc_type_script()) {
            token_amount(data.raw_data().as_ref()).ok()
        } else {
            None
        };
        if e_out.capacity_shannons != cap || e_out.token_base != actual_tok {
            return Err(format!("证据 outputs[{i}] 容量或代币面额与存盘 tx_hex 不符（疑似篡改）"));
        }
        if actual_tok.is_some() {
            has_token_out = true;
        }
        out_cap = out_cap.checked_add(cap).ok_or("证据输出容量求和溢出")?;
    }
    if ev.asset == "ckb" && has_token_out {
        return Err("证据 asset=ckb 但存盘交易含代币输出：asset 字段被篡改".into());
    }
    if ev.asset == "cwbtc" {
        if !has_token_out || !tx.raw().cell_deps().into_iter().any(|d| d == cwbtc_cell_dep()) {
            return Err("证据 asset=cwbtc 但存盘交易缺少代币输出或 cWBTC code cell_dep：asset 字段被篡改或交易损坏".into());
        }
    }
    if out_cap.checked_add(ev.fee_shannons) != Some(in_cap) {
        return Err("证据 fee_shannons 与输入/输出容量差额不符（疑似篡改）".into());
    }
    Ok(())
}

/// Decode persisted signed bytes and verify local raw-tx identity BEFORE any
/// chain query, state write or ledger mutation. CKB's tx hash commits to the
/// RAW transaction (witnesses excluded): hash `tx.raw()` and require it to
/// equal `ev.tx_hash`, so a tampered `ev.tx_hash` cannot point `status` at a
/// different committed transaction to clear in-flight claims.
fn decode_evidence_tx(ev: &TxEvidence) -> Result<(ckb_types::packed::Transaction, Vec<String>), String> {
    let bytes = hex::decode(ev.tx_hex.trim_start_matches("0x"))
        .map_err(|e| format!("decode tx_hex: {e}"))?;
    let tx = ckb_types::packed::Transaction::from_slice(&bytes)
        .map_err(|e| format!("molecule tx: {e}"))?;
    let raw_bytes = tx.raw().as_bytes();
    let local_hash = format!("0x{}", hex_encode(&ckb_hash::blake2b_256(&raw_bytes)));
    if !local_hash
        .trim_start_matches("0x")
        .eq_ignore_ascii_case(ev.tx_hash.trim_start_matches("0x"))
    {
        return Err(format!(
            "存盘交易本地哈希 {local_hash} 与证据哈希 {} 不符；拒绝按存盘记录操作，保持人工核查",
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
        return Err("存盘交易没有输入；拒绝操作".into());
    }
    let mut unique = std::collections::HashSet::new();
    if ids.iter().any(|id| !unique.insert(id.clone())) {
        return Err("存盘交易包含重复输入 outpoint；拒绝操作".into());
    }
    Ok((tx, ids))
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
    // Bind evidence tx_hash to actual signed tx bytes BEFORE trusting RPC status.
    let (_tx, ids) = decode_evidence_tx(&ev)?;
    let client = CkbRpcClient::new(ev.rpc.as_str());
    pudge::verify_network(&client).map_err(|e| e.to_string())?;
    let start = Instant::now();
    loop {
        let st = tx_status(&client, &ev.tx_hash)?;
        ev.last_status = Some(st.clone());
        update_evidence(&cli.evidence_dir, &ev)?;
        println!("{tag}: {st} (tx {})", ev.tx_hash);
        if st == "Committed" {
            // Terminal: exact verified inputs are spent on-chain; free only
            // ledger entries matching this tag AND tx_hash AND input set.
            let wallet_key = ledger_wallet_key_from_address(&ev.wallet_address)?;
            clear_committed_claims(&cli.evidence_dir, &wallet_key, tag, &ev.tx_hash, &ids)?;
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
    let mut ev = load_evidence(&cli.evidence_dir, tag)?;
    // Fast path before RPC: evidence kind must be replenish to skip ack.
    // Authoritative check also happens under WalletLock against .pending kind.
    if ev.kind != "replenish" && !cli.sender_paused_ack {
        return Err(
            "resend 会广播链上交易，非台账登记的 replenish 证据均需维护确认：确认发送器仍处于暂停排空状态后加 --sender-paused-ack".into(),
        );
    }
    let client = CkbRpcClient::new(ev.rpc.as_str());
    pudge::verify_network(&client).map_err(|e| e.to_string())?;
    let (tx, ids) = decode_evidence_tx(&ev)?;
    if ev.kind == "replenish" {
        validate_replenish_evidence_tx_consistency(&ev, &tx)?;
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
        if !cli.sender_paused_ack {
            assert_no_ack_replay_allowed(&cli.evidence_dir, &wallet_key, tag, &ev.tx_hash, &ids)?;
            // Also refuse no-ack replay if the source lock currently resolves to
            // a protected hot wallet mounted on THIS machine (e.g. hot-wallet
            // key rotated/mounted after the original claim).
            let src_lock = lock_from_address_str(&ev.wallet_address)?;
            for (p_lock, p_addr) in protected_hot_wallet_locks(&[])? {
                if src_lock == p_lock {
                    return Err(format!(
                        "证据来源钱包 lock 当前匹配受保护热钱包 {p_addr}，拒绝免 --sender-paused-ack 重播"
                    ));
                }
            }
        } else {
            assert_claimed_locked(&cli.evidence_dir, &wallet_key, tag, &ev.tx_hash, &ids)?;
        }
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
        Cmd::Replenish { secrets, to, asset, tag, outputs, count, amount, token_amount, cell_capacity, max_fee_ckb, protect_addresses, send } => {
            cmd_replenish(
                &cli,
                secrets,
                to,
                *asset,
                tag,
                outputs,
                *count,
                amount.as_deref(),
                token_amount.as_deref(),
                cell_capacity.as_deref(),
                max_fee_ckb,
                protect_addresses,
                *send,
            )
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
            claim_locked(&dir, &new_key, "new-tag", "0xdef", "split", &ids).is_err(),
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

    #[test]
    fn replenish_ckb_plan_exact_outputs_change_and_limits() {
        let o = 30_062 * CKB_SHANNONS;
        // Single output is allowed for replenish (pre-splitting is N >= 1).
        let one = plan_replenish_ckb(100_000 * CKB_SHANNONS, &[o]).unwrap();
        assert_eq!(one.len(), 2);
        assert!(one[0].destination && one[0].capacity == o);
        assert!(!one[1].destination && one[1].capacity == 0 && one[1].token_base.is_none());

        // N = 4 exact outputs + 1 trailing self change marker.
        let outs = plan_replenish_ckb(200_000 * CKB_SHANNONS, &[o, o, o, o]).unwrap();
        assert_eq!(outs.len(), 5);
        assert_eq!(outs.iter().filter(|p| p.destination).count(), 4);
        assert!(outs[..4].iter().all(|p| p.capacity == o && p.token_base.is_none()));
        assert!(!outs[4].destination && outs[4].capacity == 0);

        // Change < 61 CKB (after provisional fee) refused; >= 61 CKB accepted.
        let tight = 2 * o + 60 * CKB_SHANNONS;
        assert!(plan_replenish_ckb(tight, &[o, o]).is_err());
        let just_enough = 2 * o + MIN_OCCUPIED_CAPACITY + PROVISIONAL_FEE_SHANNONS;
        assert!(plan_replenish_ckb(just_enough, &[o, o]).is_ok());
        // Per-output minimum and empty spec refused.
        assert!(plan_replenish_ckb(100_000 * CKB_SHANNONS, &[60 * CKB_SHANNONS]).is_err());
        assert!(plan_replenish_ckb(100_000 * CKB_SHANNONS, &[]).is_err());
        // Overflow refused.
        assert!(plan_replenish_ckb(u64::MAX, &[u64::MAX, u64::MAX]).is_err());
    }

    #[test]
    fn replenish_select_plain_inputs_deterministic_largest_first() {
        let mk = |idx: u32, cap_ckb: u64| {
            let mut c = cell(cap_ckb * CKB_SHANNONS, None);
            c.outpoint = OutPoint::new_builder()
                .tx_hash(Byte32::from_slice(&[9u8; 32]).unwrap())
                .index(idx)
                .build();
            c
        };
        let pool = vec![
            mk(0, 20_000),
            mk(1, 50_000),
            mk(2, 20_000),
            mk(3, 30_000),
        ];
        let refs: Vec<&RawCell> = pool.iter().collect();
        // Needs 31,000 + 61 CKB change: 50,000 single input suffices (1 input).
        let chosen = select_plain_inputs(&refs, &[31_000 * CKB_SHANNONS]).unwrap();
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].capacity, 50_000 * CKB_SHANNONS);

        // Needs 2×30,062: largest-first picks 50,000 + 30,000 deterministically.
        let o = 30_062 * CKB_SHANNONS;
        let chosen2 = select_plain_inputs(&refs, &[o, o]).unwrap();
        assert_eq!(chosen2.len(), 2);
        assert_eq!(chosen2[0].capacity, 50_000 * CKB_SHANNONS);
        assert_eq!(chosen2[1].capacity, 30_000 * CKB_SHANNONS);
        // Input order in candidates does not affect selection.
        let mut reversed = pool.clone();
        reversed.reverse();
        let refs_rev: Vec<&RawCell> = reversed.iter().collect();
        let chosen3 = select_plain_inputs(&refs_rev, &[o, o]).unwrap();
        assert_eq!(cell_ids(&chosen2), cell_ids(&chosen3));

        // Insufficient spendable pool fails closed.
        assert!(select_plain_inputs(&refs, &[40_000 * CKB_SHANNONS, 40_000 * CKB_SHANNONS, 40_000 * CKB_SHANNONS]).is_err());
    }

    #[test]
    fn replenish_finalize_and_post_build_invariants() {
        let lock_self = Script::new_builder()
            .code_hash(SIGHASH_TYPE_HASH.pack())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![1u8; 20]).pack())
            .build();
        let lock_dest = Script::new_builder()
            .code_hash(SIGHASH_TYPE_HASH.pack())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![2u8; 20]).pack())
            .build();
        let inputs = vec![cell(200_000 * CKB_SHANNONS, None)];
        let o = 30_062 * CKB_SHANNONS;
        let planned = plan_replenish_ckb(inputs[0].capacity, &[o, o, o, o]).unwrap();
        let dep = pudge::sighash_cell_dep();
        let built = finalize(
            &inputs,
            &planned,
            &lock_self,
            &lock_dest,
            false,
            &dep,
            CKB_SHANNONS / 100, // 0.01 CKB
        )
        .unwrap();
        assert!(built.fee > 0 && built.fee <= CKB_SHANNONS / 100);
        validate_replenish_ckb(&inputs, &built.final_outputs, &planned, built.fee).unwrap();
        // Exact input cap == sum outputs + fee and tx hash commits to the raw tx.
        let sum_out: u64 = built.final_outputs.iter().map(|p| p.capacity).sum();
        assert_eq!(inputs[0].capacity, sum_out + built.fee);

        // Tampered destination amount caught.
        let mut bad = built.final_outputs.clone();
        bad[0].capacity += 1;
        let last_idx = bad.len() - 1;
        bad[last_idx].capacity -= 1;
        assert!(validate_replenish_ckb(&inputs, &bad, &planned, built.fee).is_err());

        // Change below 61 CKB caught even if capacity conservation holds.
        let fouts = vec![
            PlannedOutput { capacity: inputs[0].capacity - 60 * CKB_SHANNONS - 2000, token_base: None, destination: true },
            PlannedOutput { capacity: 60 * CKB_SHANNONS, token_base: None, destination: false },
        ];
        let err = validate_replenish_ckb(&inputs, &fouts, &fouts, 2000).unwrap_err();
        assert!(err.contains("61 CKB"), "expected change-floor error, got: {err}");

        // Wrong fee breaks conservation.
        assert!(validate_replenish_ckb(&inputs, &built.final_outputs, &planned, built.fee + 1).is_err());
    }

    #[test]
    fn replenish_choose_plan_pulls_extra_input_for_exact_fee() {
        let lock_self = Script::new_builder()
            .code_hash(SIGHASH_TYPE_HASH.pack())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![1u8; 20]).pack())
            .build();
        let lock_dest = Script::new_builder()
            .code_hash(SIGHASH_TYPE_HASH.pack())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![2u8; 20]).pack())
            .build();
        let dep = pudge::sighash_cell_dep();
        let o = 30_062 * CKB_SHANNONS;
        // Cell 1 leaves 61 CKB + 650 shannons above specs: passes provisional
        // (600 shannons) check in select_plain_inputs, but exact fee is higher.
        let c1_cap = o + MIN_OCCUPIED_CAPACITY + 650;
        let mut c1 = cell(c1_cap, None);
        let mut c2 = cell(10_000 * CKB_SHANNONS, None);
        c1.outpoint = OutPoint::new_builder()
            .tx_hash(Byte32::from_slice(&[11u8; 32]).unwrap()).index(0u32).build();
        c2.outpoint = OutPoint::new_builder()
            .tx_hash(Byte32::from_slice(&[12u8; 32]).unwrap()).index(0u32).build();

        // Sanity: coarse planner alone stops at 1 input.
        let only_c1: Vec<&RawCell> = vec![&c1];
        assert_eq!(select_plain_inputs(&only_c1, &[o]).unwrap().len(), 1);
        assert!(choose_replenish_plan(&only_c1, &[o], &lock_self, &lock_dest, &dep, 1_000_000).is_err());

        // With c2 available, exact sizing pulls it in and final change >= 61 CKB.
        let both: Vec<&RawCell> = vec![&c2, &c1];
        let (chosen, planned) = choose_replenish_plan(
            &both, &[o], &lock_self, &lock_dest, &dep, 1_000_000,
        )
        .unwrap();
        assert_eq!(chosen.len(), 2);
        let built = finalize(
            &chosen, &planned, &lock_self, &lock_dest, false, &dep, 1_000_000,
        )
        .unwrap();
        validate_replenish_ckb(&chosen, &built.final_outputs, &planned, built.fee).unwrap();
        assert!(built.final_outputs.last().unwrap().capacity >= MIN_OCCUPIED_CAPACITY);
    }

    #[test]
    fn parse_ckb_exact_decimal_and_bounds() {
        assert_eq!(parse_ckb("30062").unwrap(), 30_062 * CKB_SHANNONS);
        assert_eq!(parse_ckb("0.01").unwrap(), 1_000_000);
        assert_eq!(parse_ckb("0.00000001").unwrap(), 1);
        assert_eq!(parse_ckb("99999999.99999999").unwrap(), 9_999_999_999_999_999);
        assert_eq!(parse_ckb("100000000").unwrap(), 100_000_000 * CKB_SHANNONS);
        // >8 decimals cannot be represented exactly: refuse instead of rounding.
        assert!(parse_ckb("0.000000001").is_err());
        assert!(parse_ckb("30062.123456789").is_err());
        // Zero / negative / exponent / overflow / multiple dots refused.
        assert!(parse_ckb("0").is_err());
        assert!(parse_ckb("0.00000000").is_err());
        assert!(parse_ckb("-1").is_err());
        assert!(parse_ckb("1e5").is_err());
        assert!(parse_ckb("100000000.00000001").is_err());
        assert!(parse_ckb("1.2.3").is_err());
        assert!(parse_ckb("").is_err());
        assert!(parse_ckb("NaN").is_err());
    }

    #[test]
    fn spendable_handles_huge_min_confirmations_without_overflow() {
        let mut c = cell(1000 * CKB_SHANNONS, None);
        c.block_number = 16;
        let cells = vec![c.clone()];
        // In debug builds u64 addition overflow panics; depth must not.
        assert!(spendable(&cells, 4096, u64::MAX, &HashSet::new()).is_empty());
        assert_eq!(spendable(&cells, 4096, 4, &HashSet::new()).len(), 1);
        // tip == u64::MAX edge: block at tip has depth 0, block tip-5 has depth 5.
        assert!(!is_confirmed(u64::MAX, u64::MAX, u64::MAX));
        assert!(!is_confirmed(u64::MAX - 5, u64::MAX, 6));
        assert!(is_confirmed(u64::MAX - 5, u64::MAX, 5));
        assert!(!is_confirmed(u64::MAX, u64::MAX - 1, 0), "block above tip is not confirmed");
    }

    #[test]
    fn pending_entry_kind_and_legacy_default_protect_no_ack_resend() {
        // Legacy JSON without `kind` deserializes to None (must require ack).
        let legacy: PendingEntry = serde_json::from_str(
            r#"{"tag":"old","tx_hash":"0xabc","updated_at_unix":1}"#,
        ).unwrap();
        assert_eq!(legacy.kind, None);

        let dir = std::env::temp_dir().join(format!("faucet-ops-kind-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        with_pending_lock(&dir, "ckt1kind", || {
            claim_locked(&dir, "ckt1kind", "rep-1", "0xabc", "replenish", &["aa:0".to_string()]).unwrap();
            claim_locked(&dir, "ckt1kind", "sp-1", "0xdef", "split", &["bb:0".to_string()]).unwrap();
            let p = load_pending_strict(&dir, "ckt1kind").unwrap();
            assert_eq!(p["aa:0"].kind.as_deref(), Some("replenish"));
            assert_eq!(p["bb:0"].kind.as_deref(), Some("split"));
            Ok(())
        }).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn choose_replenish_plan_destination_shortfall_does_not_pull_inputs() {
        let lock_self = Script::new_builder()
            .code_hash(SIGHASH_TYPE_HASH.pack())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![1u8; 20]).pack())
            .build();
        // Large-args custom destination lock needs MORE than 61 CKB occupied.
        let lock_dest = Script::new_builder()
            .code_hash(SIGHASH_TYPE_HASH.pack())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![2u8; 300]).pack())
            .build();
        let dep = pudge::sighash_cell_dep();
        let pool: Vec<RawCell> = (0..5)
            .map(|i| {
                let mut c = cell(100_000 * CKB_SHANNONS, None);
                c.outpoint = OutPoint::new_builder()
                    .tx_hash(Byte32::from_slice(&[20u8; 32]).unwrap()).index(i as u32).build();
                c
            })
            .collect();
        let refs: Vec<&RawCell> = pool.iter().collect();
        // Compute exact fee of the initial 1-input prefix and set max_fee to
        // THAT exact value: any wrongly pulled extra input would push fee
        // above max_fee ("超过上限"), so getting "输出 1 ... 低于实际占用"
        // proves it failed immediately on destination WITHOUT looping.
        let init_planned = plan_replenish_ckb(pool[0].capacity, &[MIN_OCCUPIED_CAPACITY]).unwrap();
        // Compute exact 1-input fee via assemble + witness sizing (skips the
        // occupied-capacity gate that fails on purpose for big-args dest_lock).
        let draft = assemble(
            &pool[..1], &init_planned, &lock_self, &lock_dest, false, &dep, PROVISIONAL_FEE_SHANNONS,
        ).unwrap();
        let w0 = WitnessArgs::new_builder().lock(Some(Bytes::from(vec![0u8; 65]).pack())).build();
        let sized = draft.as_advanced_builder().set_witnesses(vec![w0.as_bytes().pack()]).build();
        let init_fee = pudge::fee_for_weight(pudge::tx_weight(sized.data().as_bytes().len(), CYCLE_BUDGET))
            + FEE_MARGIN_SHANNONS;
        let err = choose_replenish_plan(
            &refs, &[MIN_OCCUPIED_CAPACITY], &lock_self, &lock_dest, &dep, init_fee,
        ).unwrap_err();
        assert!(err.starts_with("输出 1 ") && err.contains("低于实际占用"), "expected immediate destination occupied error without pulling inputs, got: {err}");

        // Direct flag assertions (independent of cycle-budget fee plateaus):
        // destination shortfall must flag change_below_occupied = false; a
        // change shortfall on standard locks must flag true.
        let dest_short = finalize_detail(
            &pool[..1], &init_planned, &lock_self, &lock_dest, false, &dep, 1_000_000,
        ).err().expect("dest shortfall err");
        assert!(!dest_short.change_below_occupied, "dest shortfall must not trigger input top-up");

        let manual_plan = vec![
            PlannedOutput { capacity: 99_960 * CKB_SHANNONS, token_base: None, destination: false },
            PlannedOutput { capacity: 0, token_base: None, destination: false },
        ];
        let big_in = vec![cell(100_000 * CKB_SHANNONS, None)];
        let chg_short = finalize_detail(
            &big_in, &manual_plan, &lock_self, &lock_self, false, &dep, 1_000_000,
        ).err().expect("change shortfall err");
        assert!(chg_short.change_below_occupied, "change shortfall must flag change_below_occupied = true");
    }

    #[test]
    fn no_ack_helper_rejects_split_claim_even_if_evidence_kind_replenish() {
        let dir = std::env::temp_dir().join(format!("faucet-ops-noack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // Ledger claimed by a REAL "split" command; if local evidence JSON
        // `kind` were tampered from "split" to "replenish", cmd_resend's
        // evidence fast-path sees "replenish" and calls this helper.
        let ids = vec!["cc:0".to_string(), "cc:1".to_string()];
        claim_pending(&dir, "ckt1hot", "split-tag", "0xabc", &ids).unwrap(); // helper records kind="split"
        assert!(assert_claimed(&dir, "ckt1hot", "split-tag", "0xabc", &ids).is_ok());
        let err = assert_no_ack_replay_allowed(&dir, "ckt1hot", "split-tag", "0xabc", &ids).unwrap_err();
        assert!(err.contains("拒绝免 --sender-paused-ack 重播"));
        // With ack present, normal assert_claimed_locked still passes.
        assert!(assert_claimed_locked(&dir, "ckt1hot", "split-tag", "0xabc", &ids).is_ok());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn decode_and_clear_committed_claims_bind_tx_and_inputs() {
        use ckb_types::core::{Capacity, TransactionBuilder};
        let op = OutPoint::new_builder()
            .tx_hash(Byte32::from_slice(&[0xabu8; 32]).unwrap()).index(3u32).build();
        let lock = Script::new_builder()
            .code_hash(SIGHASH_TYPE_HASH.pack())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![0x33u8; 20]).pack())
            .build();
        let tx_view = TransactionBuilder::default()
            .input(CellInput::new_builder().previous_output(op.clone()).build())
            .output(
                CellOutput::new_builder()
                    .lock(lock)
                    .capacity(Capacity::shannons(61 * CKB_SHANNONS).pack())
                    .build(),
            )
            .output_data(Bytes::new().pack())
            .build();
        // ev.tx_hash is raw-tx hash; ev.tx_hex is full molecule transaction.
        let tx_hash = format!("0x{}", hex_encode(tx_view.hash().as_slice()));
        let tx_hex = format!("0x{}", hex_encode(&tx_view.data().as_bytes()));
        let expected_id = outpoint_id(&op);

        let dir = std::env::temp_dir().join(format!("faucet-ops-statusclr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let wkey = "ckt1clr";
        claim_locked(&dir, wkey, "tagA", &tx_hash, "replenish", std::slice::from_ref(&expected_id)).unwrap();

        let mut ev = TxEvidence {
            tag: "tagA".into(), kind: "replenish".into(), asset: "ckb".into(), network: "ckb_testnet".into(),
            rpc: "http://127.0.0.1:1".into(), wallet_address: wkey.into(), destination_address: None,
            inputs: vec![], outputs: vec![], fee_shannons: 0, tx_hash: tx_hash.clone(), tx_hex,
            created_at_unix: 0, sent: true, sent_at_unix: Some(0), last_status: None,
        };
        let (_tx, ids) = decode_evidence_tx(&ev).unwrap();
        assert_eq!(ids, vec![expected_id.clone()]);

        // Conflicting ledger entry for SAME tag (different input/tx_hash):
        // clear_committed_claims must refuse and clear NOTHING.
        with_pending_lock(&dir, wkey, || {
            let mut p = load_pending_strict(&dir, wkey)?;
            p.insert("dd:9".to_string(), PendingEntry {
                tag: "tagA".into(), tx_hash: "0xdeadbeef".into(),
                updated_at_unix: 0, kind: Some("replenish".into()),
            });
            save_pending(&dir, wkey, &p)
        }).unwrap();
        assert!(clear_committed_claims(&dir, wkey, "tagA", &tx_hash, &ids).is_err());
        assert_eq!(pending_count(&dir, wkey), 2, "nothing cleared on mismatch");

        // Tampered ev.tx_hash pointing at another hash fails identity check:
        ev.tx_hash = format!("0x{}", "11".repeat(32));
        assert!(decode_evidence_tx(&ev).is_err());

        // Clean up bogus entry, then real Committed cleanup clears exact entry.
        clear_pending_tag(&dir, wkey, "tagA").unwrap();
        claim_locked(&dir, wkey, "tagA", &tx_hash, "replenish", &[expected_id]).unwrap();
        clear_committed_claims(&dir, wkey, "tagA", &tx_hash, &ids).unwrap();
        assert_eq!(pending_count(&dir, wkey), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replenish_cli_arg_rules() {
        let base = [
            "faucet-ops", "replenish",
            "--secrets", "/tmp/src.json",
            "--to", "ckt1example",
            "--tag", "rep-1",
        ];
        let ok1: Vec<&str> = base.iter().copied().chain(["--outputs", "30062,30062"]).collect();
        assert!(Cli::try_parse_from(ok1).is_ok());

        let ok2: Vec<&str> = base.iter().copied().chain(["--count", "4", "--amount", "30062"]).collect();
        assert!(Cli::try_parse_from(ok2).is_ok());

        // Missing denomination spec: pure spec parser reports clear error.
        let cli_missing = Cli::try_parse_from(base).unwrap();
        if let Cmd::Replenish { asset, outputs, count, amount, token_amount, cell_capacity, .. } = &cli_missing.cmd {
            assert!(parse_replenish_spec(*asset, outputs, *count, amount.as_deref(), token_amount.as_deref(), cell_capacity.as_deref()).is_err());
        }
        // Mixing --outputs with --count/--amount is refused by clap.
        let mix: Vec<&str> = base.iter().copied().chain(["--outputs", "30062", "--count", "2", "--amount", "30062"]).collect();
        assert!(Cli::try_parse_from(mix).is_err());
        // --count alone / --amount alone refused by pure spec parser with clear error.
        for extra in [["--count", "4"].as_slice(), ["--amount", "30062"].as_slice()] {
            let argv: Vec<&str> = base.iter().copied().chain(extra.iter().copied()).collect();
            let cli = Cli::try_parse_from(argv).unwrap();
            if let Cmd::Replenish { asset, outputs, count, amount, token_amount, cell_capacity, .. } = &cli.cmd {
                assert!(parse_replenish_spec(*asset, outputs, *count, amount.as_deref(), token_amount.as_deref(), cell_capacity.as_deref()).is_err());
            }
        }
        // cwbtc missing --count must produce the --count guidance, NOT a bogus --outputs error.
        let argv: Vec<&str> = base.iter().copied().chain(["--asset", "cwbtc", "--token-amount", "100", "--cell-capacity", "200"]).collect();
        let cli = Cli::try_parse_from(argv).unwrap();
        if let Cmd::Replenish { asset, outputs, count, amount, token_amount, cell_capacity, .. } = &cli.cmd {
            let err = parse_replenish_spec(*asset, outputs, *count, amount.as_deref(), token_amount.as_deref(), cell_capacity.as_deref()).unwrap_err();
            assert!(err.contains("--count") && !err.contains("--outputs a"), "{err}");
        }
    }

    #[test]
    fn parse_cwbtc_exact_decimal_and_u64_bounds() {
        assert_eq!(parse_cwbtc("100").unwrap(), 10_000_000_000);
        assert_eq!(parse_cwbtc("100.5").unwrap(), 10_050_000_000);
        assert_eq!(parse_cwbtc("0.00000001").unwrap(), 1);
        assert_eq!(parse_cwbtc(".5").unwrap(), 50_000_000);
        assert_eq!(parse_cwbtc("184467440737.09551615").unwrap(), u64::MAX);
        for bad in [
            "0", "0.00000000", "-1", "+1", "1e2", "100.123456789", "0.000000001",
            "184467440737.09551616", "999999999999999999999", "1.2.3", "", "NaN",
        ] {
            assert!(parse_cwbtc(bad).is_err(), "must reject {bad}");
        }
    }

    fn cwbtc_test_locks() -> (Script, Script, CellDep) {
        let mk = |b: u8| Script::new_builder()
            .code_hash(SIGHASH_TYPE_HASH.pack())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![b; 20]).pack())
            .build();
        (mk(1), mk(2), pudge::sighash_cell_dep())
    }

    fn indexed_cell(idx: u32, cap_ckb: u64, tok_base: Option<u64>) -> RawCell {
        let mut c = cell(cap_ckb * CKB_SHANNONS, tok_base.map(|t| t as u128));
        c.outpoint = OutPoint::new_builder()
            .tx_hash(Byte32::from_slice(&[0x77u8; 32]).unwrap())
            .index(idx)
            .build();
        c
    }

    #[test]
    fn cwbtc_replenish_spec_and_cli_rules() {
        let s = parse_replenish_spec(
            AssetArg::Cwbtc, &[], Some(2), None, Some("100.5"), Some("200"),
        ).unwrap();
        assert_eq!(s, ReplenishSpec::Cwbtc { token_base: 10_050_000_000, cell_capacity: 200 * CKB_SHANNONS, count: 2 });

        // Cross-asset parameter confusion must fail, never silently reinterpret CKB as cWBTC.
        assert!(parse_replenish_spec(AssetArg::Ckb, &[], Some(1), None, Some("100"), Some("200")).is_err());
        assert!(parse_replenish_spec(AssetArg::Ckb, &["30062".into()], None, None, Some("100"), None).is_err());
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &["200".into()], Some(1), None, Some("100"), Some("200")).is_err());
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], Some(1), Some("200"), Some("100"), Some("200")).is_err());
        // Missing / out-of-range fields.
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], None, None, Some("100"), Some("200")).is_err());
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], Some(0), None, Some("100"), Some("200")).is_err());
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], Some(1001), None, Some("100"), Some("200")).is_err());
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], Some(1), None, None, Some("200")).is_err());
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], Some(1), None, Some("100"), None).is_err());
        // Token > 0 / <=8 decimals / overflow; capacity >= 146 CKB.
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], Some(1), None, Some("0"), Some("200")).is_err());
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], Some(1), None, Some("100.000000001"), Some("200")).is_err());
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], Some(1), None, Some("184467440737.09551616"), Some("200")).is_err());
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], Some(1), None, Some("100"), Some("145.99999999")).is_err());
        assert!(parse_replenish_spec(AssetArg::Cwbtc, &[], Some(1), None, Some("100"), Some("60")).is_err());

        // Clap-level mutual exclusion.
        let base = ["faucet-ops", "replenish", "--secrets", "/tmp/s.json", "--to", "ckt1x", "--tag", "t"];
        assert!(Cli::try_parse_from(base.iter().copied().chain(["--asset", "cwbtc", "--count", "2", "--token-amount", "100", "--cell-capacity", "200"]).collect::<Vec<_>>()).is_ok());
        assert!(Cli::try_parse_from(base.iter().copied().chain(["--asset", "cwbtc", "--outputs", "200", "--token-amount", "100"]).collect::<Vec<_>>()).is_err());
        assert!(Cli::try_parse_from(base.iter().copied().chain(["--outputs", "200", "--token-amount", "100"]).collect::<Vec<_>>()).is_err());
    }

    #[test]
    fn choose_cwbtc_replenish_change_conservation_and_determinism() {
        let (self_lock, dest_lock, dep) = cwbtc_test_locks();
        assert!(occupied_shannons_for(&self_lock, true).unwrap() <= CWBTC_MIN_TOKEN_CHANGE);
        // Two 150 cWBTC @ 200 CKB + one 80 cWBTC @ 200 CKB; 3x1000 CKB plain.
        let t1 = indexed_cell(0, 200, Some(15_000_000_000));
        let t2 = indexed_cell(1, 200, Some(15_000_000_000));
        let t3 = indexed_cell(2, 200, Some(8_000_000_000));
        let p1 = indexed_cell(10, 1_000, None);
        let p2 = indexed_cell(11, 1_000, None);
        let tokens = vec![&t3, &t2, &t1];
        let plains = vec![&p2, &p1];

        // Request N=2 x 100 cWBTC @ 200 CKB: largest-first picks 2x150 cWBTC
        // (300 cWBTC in -> 200 cWBTC dest + 100 cWBTC token change).
        let (chosen, planned) = choose_replenish_cwbtc_plan(
            &tokens, &plains, 10_000_000_000, 200 * CKB_SHANNONS, 2,
            &self_lock, &dest_lock, &dep, 1_000_000,
        ).unwrap();
        assert_eq!(chosen.iter().filter(|c| c.is_cwbtc_token()).count(), 2, "fewest token inputs");
        assert_eq!(planned.len(), 4, "2 dest token + 1 token change + 1 plain change");
        assert_eq!(planned[2].token_base, Some(10_000_000_000));
        assert!(!planned[2].destination && planned[2].capacity >= CWBTC_MIN_TOKEN_CHANGE);

        let built = finalize(&chosen, &planned, &self_lock, &dest_lock, true, &dep, 1_000_000).unwrap();
        validate_replenish_cwbtc(&chosen, &built.final_outputs, &planned, built.fee, 1_000_000).unwrap();
        assert!(built.view.cell_deps().into_iter().any(|d| d == cwbtc_cell_dep()));
        assert!(built.view.cell_deps().into_iter().any(|d| d == dep));
        let out_tok: u128 = built.final_outputs.iter().map(|o| o.token_base.unwrap_or(0)).sum();
        assert_eq!(out_tok, 30_000_000_000, "no mint, no burn");

        // Reversing candidate order yields identical selection.
        let tokens_rev = vec![&t1, &t2, &t3];
        let plains_rev = vec![&p1, &p2];
        let (chosen_rev, planned_rev) = choose_replenish_cwbtc_plan(
            &tokens_rev, &plains_rev, 10_000_000_000, 200 * CKB_SHANNONS, 2,
            &self_lock, &dest_lock, &dep, 1_000_000,
        ).unwrap();
        assert_eq!(cell_ids(&chosen), cell_ids(&chosen_rev));
        assert_eq!(planned.len(), planned_rev.len());
        // count upper bound enforced in pure planner too.
        assert!(choose_replenish_cwbtc_plan(
            &tokens, &plains, 1, 146 * CKB_SHANNONS, 1001,
            &self_lock, &dest_lock, &dep, 1_000_000,
        ).is_err());

        // Destination occupied-capacity shortfall fails fast WITHOUT pulling
        // extra plain inputs (even when max_fee is tiny, error is occupied not fee).
        let big_dest_lock = Script::new_builder()
            .code_hash(SIGHASH_TYPE_HASH.pack())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![3u8; 300]).pack())
            .build();
        let dest_err = choose_replenish_cwbtc_plan(
            &[&t1], &plains, 15_000_000_000, 200 * CKB_SHANNONS, 1,
            &self_lock, &big_dest_lock, &dep, 100_000,
        ).unwrap_err();
        assert!(dest_err.contains("低于实际占用") && !dest_err.contains("超过上限"), "{dest_err}");

        // Exact token match: NO token change output (only 1 plain change).
        let one_tok = vec![&t1];
        let (c_exact, p_exact) = choose_replenish_cwbtc_plan(
            &one_tok, &plains, 15_000_000_000, 200 * CKB_SHANNONS, 1,
            &self_lock, &dest_lock, &dep, 1_000_000,
        ).unwrap();
        assert_eq!(p_exact.len(), 2);
        assert!(p_exact[0].destination && p_exact[0].token_base == Some(15_000_000_000));
        assert!(!p_exact[1].destination && p_exact[1].token_base.is_none());
        let b_exact = finalize(&c_exact, &p_exact, &self_lock, &dest_lock, true, &dep, 1_000_000).unwrap();
        validate_replenish_cwbtc(&c_exact, &b_exact.final_outputs, &p_exact, b_exact.fee, 1_000_000).unwrap();

        // Token insufficient.
        let err = choose_replenish_cwbtc_plan(
            &tokens, &plains, 10_000_000_000, 200 * CKB_SHANNONS, 10,
            &self_lock, &dest_lock, &dep, 1_000_000,
        ).unwrap_err();
        assert!(err.contains("cWBTC 代币不足"), "{err}");

        // Plain capacity insufficient to top up low-capacity token cells.
        let low_cap_tok = indexed_cell(30, 146, Some(10_000_000_000));
        let tiny_plain = indexed_cell(31, 100, None);
        let lt = vec![&low_cap_tok];
        let lp = vec![&tiny_plain];
        let err = choose_replenish_cwbtc_plan(
            &lt, &lp, 10_000_000_000, 500 * CKB_SHANNONS, 1,
            &self_lock, &dest_lock, &dep, 1_000_000,
        ).unwrap_err();
        assert!(err.contains("容量不足"), "{err}");

        // Fee cap failure is fail-fast (not retried as change shortfall).
        let err = choose_replenish_cwbtc_plan(
            &tokens, &plains, 10_000_000_000, 200 * CKB_SHANNONS, 2,
            &self_lock, &dest_lock, &dep, 1, // 1 shannon max fee
        ).unwrap_err();
        assert!(err.contains("超过上限"), "{err}");

        // Post-build tamper matrix: conservation, change direction/dust, foreign inputs.
        let mut bad = built.final_outputs.clone();
        bad[0].token_base = Some(9_000_000_000); // mint/burn mismatch vs input? adjust change too:
        assert!(validate_replenish_cwbtc(&chosen, &bad, &planned, built.fee, 1_000_000).is_err());
        let mut bad_change = built.final_outputs.clone();
        let last = bad_change.len() - 1;
        bad_change[last].destination = true; // change sent to hot wallet
        assert!(validate_replenish_cwbtc(&chosen, &bad_change, &planned, built.fee, 1_000_000).is_err());
        let mut dust_plain = built.final_outputs.clone();
        let last = dust_plain.len() - 1;
        let diff = dust_plain[last].capacity - 60 * CKB_SHANNONS;
        dust_plain[last].capacity -= diff;
        dust_plain[0].capacity += diff; // keep cap conserved, still dust change
        assert!(validate_replenish_cwbtc(&chosen, &dust_plain, &planned, built.fee, 1_000_000).is_err());
        assert!(validate_replenish_cwbtc(&chosen, &built.final_outputs, &planned, built.fee + 1, 1_000_000).is_err());
        assert!(validate_replenish_cwbtc(&chosen, &built.final_outputs, &planned, built.fee, built.fee - 1).is_err());
        let mut foreign_in = chosen.clone();
        let mut other = indexed_cell(99, 500, None);
        other.type_ = Some(Script::new_builder()
            .code_hash(Byte32::from_slice(&[0x99u8; 32]).unwrap())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::new().pack()).build());
        other.data = Bytes::from(vec![0u8; 16]);
        foreign_in.push(other);
        assert!(validate_replenish_cwbtc(&foreign_in, &built.final_outputs, &planned, built.fee, 1_000_000).is_err());
    }

    #[test]
    fn replenish_evidence_consistency_binds_asset_and_tx() {
        let (self_lock, dest_lock, dep) = cwbtc_test_locks();
        let inputs = vec![indexed_cell(0, 1000, Some(20_000_000_000)), indexed_cell(1, 500, None)];
        let planned = build_cwbtc_planned(10_000_000_000, 200 * CKB_SHANNONS, 1, 10_000_000_000, 200 * CKB_SHANNONS);
        let built = finalize(&inputs, &planned, &self_lock, &dest_lock, true, &dep, 1_000_000).unwrap();
        let tx = built.view.data();
        let mk_ev = |asset: &str, view: &TransactionView| TxEvidence {
            tag: "t".into(), kind: "replenish".into(), asset: asset.into(), network: "ckb_testnet".into(),
            rpc: "http://x".into(),
            wallet_address: faucet::pudge_cwbtc::pudge_address_of_lock(&self_lock),
            destination_address: Some(faucet::pudge_cwbtc::pudge_address_of_lock(&dest_lock)),
            inputs: inputs.iter().map(|c| EvidenceCell { outpoint: Some(c.id()), capacity_shannons: c.capacity, token_base: c.token_base(), lock: "self".into() }).collect(),
            outputs: view.outputs().into_iter().zip(view.outputs_data().into_iter()).map(|(o, d)| EvidenceCell {
                outpoint: None,
                capacity_shannons: o.capacity().unpack(),
                token_base: if o.type_().to_opt().is_some() { token_amount(d.raw_data().as_ref()).ok() } else { None },
                lock: if o.lock() == self_lock { "self".into() } else { "destination".into() },
            }).collect(),
            fee_shannons: built.fee,
            tx_hash: built.tx_hash.clone(),
            tx_hex: format!("0x{}", hex_encode(&built.view.data().as_bytes())),
            created_at_unix: 0, sent: false, sent_at_unix: None, last_status: None,
        };
        let ev_cwbtc = mk_ev("cwbtc", &built.view);
        validate_replenish_evidence_tx_consistency(&ev_cwbtc, &tx).unwrap();
        let mut bad = ev_cwbtc.clone();
        bad.asset = "ckb".into();
        assert!(validate_replenish_evidence_tx_consistency(&bad, &tx).is_err(), "asset flip cwbtc->ckb must fail");
        let mut bad2 = ev_cwbtc.clone();
        bad2.asset = "unknown".into();
        assert!(validate_replenish_evidence_tx_consistency(&bad2, &tx).is_err());
        let mut bad3 = ev_cwbtc.clone();
        bad3.outputs[0].token_base = Some(1);
        assert!(validate_replenish_evidence_tx_consistency(&bad3, &tx).is_err());
        let mut bad4 = ev_cwbtc.clone();
        bad4.fee_shannons += 1;
        assert!(validate_replenish_evidence_tx_consistency(&bad4, &tx).is_err());
        let mut bad5 = ev_cwbtc.clone();
        bad5.outputs[0].lock = "self".into();
        assert!(validate_replenish_evidence_tx_consistency(&bad5, &tx).is_err(), "lock label tamper must fail");

        // Plain CKB replenish evidence consistency + cwbtc asset flip.
        let ckb_in = vec![indexed_cell(5, 100_000, None)];
        let ckb_planned = plan_replenish_ckb(ckb_in[0].capacity, &[30_062 * CKB_SHANNONS, 30_062 * CKB_SHANNONS]).unwrap();
        let ckb_built = finalize(&ckb_in, &ckb_planned, &self_lock, &dest_lock, false, &dep, 1_000_000).unwrap();
        let mut ev_ckb = mk_ev("ckb", &ckb_built.view);
        ev_ckb.inputs = ckb_in.iter().map(|c| EvidenceCell { outpoint: Some(c.id()), capacity_shannons: c.capacity, token_base: None, lock: "self".into() }).collect();
        validate_replenish_evidence_tx_consistency(&ev_ckb, &ckb_built.view.data()).unwrap();
        ev_ckb.asset = "cwbtc".into();
        assert!(validate_replenish_evidence_tx_consistency(&ev_ckb, &ckb_built.view.data()).is_err(), "asset flip ckb->cwbtc must fail");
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
