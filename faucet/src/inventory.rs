//! Read-only dual-asset wallet inventory reconciliation (docs/architecture.md §5).
//!
//! This module backs the operator runbook and local isolated drill ONLY:
//!   * It opens SQLite strictly read-only (no migrations, no mode claim, no
//!     writes) and never exposes an HTTP endpoint or triggers replenishment.
//!   * It reconciles the two hot wallets separately (native CKB vs dedicated
//!     cWBTC wallet): available cells vs in-flight occupied cells vs
//!     terminally rejected occupancy vs indexer-lagged already-spent cells.
//!   * SQLite `input_occupancies` is authoritative for in-flight protection:
//!     outpoints occupied by `batched`/`broadcast` (non-rejected) batches are
//!     NEVER counted as available even if a lagging indexer still serves them
//!     and the node still reports them `live`.
//!   * cWBTC availability judges token balance, CKB capacity/fee coverage and
//!     allocatable input count together, using the exact same pure selection
//!     helper (`select_cwbtc_prefix`) as the real sender engine.
//!
//! Units (explicit on every report):
//!   * capacity & fees: shannons (1 CKB = 10^8 shannons); CKB claim
//!     `amount_base` in SQLite is in whole CKB units (10_000/100_000/300_000).
//!   * cWBTC: 8-decimal base units (1 cWBTC = 10^8 base units; 1 claim =
//!     10_000_000_000 base units), 16-byte little-endian on chain.
//!   * timestamps: unix seconds (UTC); block heights: integer block numbers.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;

use ckb_jsonrpc_types as json;
use ckb_sdk::rpc::{
    ckb_indexer::{Order, ScriptType, SearchKey, SearchMode},
    CkbRpcClient, IndexerRpcClient,
};
use ckb_sdk::traits::LiveCell;
use ckb_types::{
    bytes::Bytes,
    packed::{CellOutput, OutPoint, Script},
    prelude::*,
    H256,
};
use serde::Serialize;
use sqlx::{FromRow, SqlitePool};

use crate::pudge::{
    hex_encode, outpoint_id, recipient_outputs, select_fundable_run, verify_network, CKB_SHANNONS,
    MIN_OCCUPIED_CAPACITY,
};
use crate::pudge_cwbtc::{
    cwbtc_code_hash, cwbtc_type_script, select_cwbtc_prefix, token_amount,
    RECIPIENT_CAPACITY_SHANNONS,
};
use crate::{Asset, ClaimRow, CWBTC_BASE_UNIT, CWBTC_CLAIM_BASE};

/// Same lower-bound provisional fee used by `PudgeInner::build_tx_blocking`.
const CKB_PROVISIONAL_FEE_SHANNONS: u64 = 600;
/// Same conservative per-batch fee allowance used by `select_cwbtc_prefix`.
const CWBTC_PREFIX_FEE_ALLOWANCE_SHANNONS: u64 = 2_000;
/// Minimum occupied capacity of a cWBTC change output (16-byte xUDT data).
const CWBTC_TOKEN_CHANGE_MIN_SHANNONS: u64 = 146 * CKB_SHANNONS;

#[derive(Debug)]
pub enum InventoryError {
    Sqlx(sqlx::Error),
    Task(String),
    /// Redaction-safe message (never carries key material).
    Node(String),
}

impl fmt::Display for InventoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InventoryError::Sqlx(e) => write!(f, "sqlite read failed: {e}"),
            InventoryError::Task(e) => write!(f, "inventory scan task failed: {e}"),
            InventoryError::Node(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for InventoryError {}

impl From<sqlx::Error> for InventoryError {
    fn from(e: sqlx::Error) -> Self {
        InventoryError::Sqlx(e)
    }
}

/// Parameters for one single-wallet read-only snapshot.
#[derive(Debug, Clone)]
pub struct InventoryQuery {
    pub rpc: String,
    pub indexer: String,
    pub asset: Asset,
    /// Expected hot-wallet lock (from the operator's 0600 key file).
    pub lock: Script,
    pub wallet_address: String,
    pub min_confirmations: u64,
    pub max_fee_shannons: u64,
    /// Sender batch recipient cap (`--sender-max-recipients`), aligned with
    /// `Sender::oldest_queued`'s `LIMIT ?`.
    pub max_recipients: usize,
    /// Local unix timestamp (seconds) captured when the operator started the read.
    pub read_at_unix: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CellEntry {
    pub outpoint: String,
    pub capacity_shannons: u64,
    pub capacity_ckb: String,
    /// Present only for valid cWBTC token cells (8-decimal base units).
    pub token_base: Option<u128>,
    pub token_cwbtc: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InFlightBatch {
    pub batch_id: i64,
    pub tx_hash: String,
    pub db_status: String,
    /// Observed at snapshot time via `get_transaction` on the gated node.
    pub node_status: String,
    pub claim_count: i64,
    pub occupied_inputs: Vec<CellEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InventoryReport {
    pub asset: String,
    pub wallet_address: String,
    pub lock_script_hash: String,
    pub sender_mode: Option<String>,
    pub read_at_unix: i64,
    pub chain: String,
    pub indexer_tip_block: u64,
    pub indexer_tip_hash: String,
    pub min_confirmations: u64,
    pub max_fee_shannons: u64,
    pub max_fee_ckb: String,
    pub max_recipients: usize,
    pub queued_claims: i64,
    /// Number of oldest queued claims considered for the next single batch
    /// (`min(queued_claims, max_recipients)`).
    pub batch_candidate_claims: usize,
    pub queued_amount_base: String,
    pub queued_amount_display: String,
    /// Allocatable inputs right now (confirmed, unoccupied, node-verified live).
    pub available_cells: Vec<CellEntry>,
    pub available_plain_ckb_cells: usize,
    pub available_token_cells: usize,
    pub available_capacity_shannons: u64,
    pub available_capacity_ckb: String,
    pub available_token_base: u128,
    pub available_token_cwbtc: String,
    /// In-flight batches (`batched`/`broadcast`, not rejected) and their inputs.
    pub in_flight_batches: Vec<InFlightBatch>,
    pub in_flight_cells: usize,
    /// Sum of capacities of occupied inputs still visible in the indexer.
    pub in_flight_capacity_shannons: u64,
    /// In-flight occupied inputs no longer returned by the caught-up indexer
    /// (their exact capacity is not in SQLite; see `in_flight_output_capacity_shannons`).
    pub in_flight_capacity_unknown_cells: usize,
    /// Exact sum of output capacities decoded from persisted signed `batches.tx_hex`
    /// for in-flight batches whose input capacity is not visible in the indexer.
    pub in_flight_output_capacity_shannons: u64,
    /// Exact in-flight token input total: indexer-visible cells, completed
    /// from persisted signed `batches.tx_hex` output conservation when the
    /// caught-up indexer no longer returns the spent token inputs.
    pub in_flight_token_base: u128,
    /// Terminally rejected batches keep their occupancy for manual review.
    pub rejected_batch_count: i64,
    pub rejected_occupied_cells: usize,
    pub rejected_occupied_capacity_shannons: u64,
    pub rejected_occupied_capacity_unknown_cells: usize,
    pub rejected_occupied_token_base: u128,
    /// Cells still returned by a lagging indexer although SQLite already
    /// consumed them in a confirmed/rejected batch (never re-allocatable).
    pub lagged_spent_cells: usize,
    /// Indexer cells below `min_confirmations` (not yet allocatable).
    pub unconfirmed_cells: usize,
    /// Cells ignored because of unexpected type script or malformed data.
    pub skipped_cells: usize,
    /// Maximum prefix of the oldest queued claims the current available cells
    /// can fund (same pre-selection helper as the sender engine).
    pub max_fundable_queued_claims: usize,
    /// Explicit stop / action reasons an operator should check.
    pub stop_reasons: Vec<String>,
}

#[derive(Debug, FromRow)]
struct OccupiedRow {
    batch_id: i64,
    batch_asset: String,
    tx_hash: String,
    tx_hex: Vec<u8>,
    batch_status: String,
    rejected_at: Option<i64>,
    input_hash: Vec<u8>,
    output_index: i64,
    claim_count: i64,
}

#[derive(Debug)]
struct OccupiedBatch {
    batch_id: i64,
    batch_asset: String,
    tx_hash: String,
    tx_hex: Vec<u8>,
    db_status: String,
    rejected_at: Option<i64>,
    claim_count: i64,
    inputs: Vec<(Vec<u8>, i64)>,
}

/// Open a SQLite database strictly read-only: never creates a file, never
/// runs migrations and never claims a sender mode.
pub async fn connect_read_only(db_path: &str) -> Result<SqlitePool, InventoryError> {
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(false)
        .read_only(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    Ok(SqlitePool::connect_with(opts).await?)
}

/// Take one read-only snapshot of a single hot wallet. SQLite reads finish
/// before any node/indexer RPC starts; no SQLite transaction is held across
/// network I/O.
pub async fn snapshot_wallet(
    pool: &SqlitePool,
    query: InventoryQuery,
) -> Result<InventoryReport, InventoryError> {
    let sender_mode: Option<String> =
        sqlx::query_scalar("SELECT value FROM meta WHERE key = 'sender_mode'")
            .fetch_optional(pool)
            .await?;

    let queued_claims: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM claims WHERE status = 'queued' AND asset = ?")
            .bind(query.asset.as_str())
            .fetch_one(pool)
            .await?;
    let queued_amount: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_base), 0) FROM claims WHERE status = 'queued' AND asset = ?",
    )
    .bind(query.asset.as_str())
    .fetch_one(pool)
    .await?;
    let queued_amount = queued_amount.max(0) as u128;
    let queued: Vec<ClaimRow> = sqlx::query_as(
        "SELECT id, asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, \
         amount_base, source_ip, status, created_at, batch_id \
         FROM claims WHERE status = 'queued' AND asset = ? ORDER BY id LIMIT ?",
    )
    .bind(query.asset.as_str())
    .bind(query.max_recipients.max(1) as i64)
    .fetch_all(pool)
    .await?;

    let rows: Vec<OccupiedRow> = sqlx::query_as(
        "SELECT io.batch_id, b.asset AS batch_asset, b.tx_hash, b.tx_hex, b.status AS batch_status, \
         b.rejected_at, io.tx_hash AS input_hash, io.output_index, \
         (SELECT COUNT(*) FROM claims c WHERE c.batch_id = b.id) AS claim_count \
         FROM input_occupancies io JOIN batches b ON b.id = io.batch_id \
         ORDER BY io.batch_id, io.tx_hash, io.output_index",
    )
    .fetch_all(pool)
    .await?;
    let mock_inventory: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mock_inputs")
        .fetch_one(pool)
        .await?;

    let mut batches: BTreeMap<i64, OccupiedBatch> = BTreeMap::new();
    let mut occupancy_by_outpoint: HashMap<String, i64> = HashMap::new();
    for row in rows {
        let id = format!("{}:{}", hex_encode(&row.input_hash), row.output_index);
        occupancy_by_outpoint.insert(id, row.batch_id);
        let entry = batches
            .entry(row.batch_id)
            .or_insert_with(|| OccupiedBatch {
                batch_id: row.batch_id,
                batch_asset: row.batch_asset.clone(),
                tx_hash: row.tx_hash.clone(),
                tx_hex: row.tx_hex.clone(),
                db_status: row.batch_status.clone(),
                rejected_at: row.rejected_at,
                claim_count: row.claim_count,
                inputs: Vec::new(),
            });
        entry.inputs.push((row.input_hash, row.output_index));
    }

    let queued = QueuedSummary {
        rows: queued,
        total_count: queued_claims,
        total_amount: queued_amount,
    };

    tokio::task::spawn_blocking(move || {
        scan_wallet_blocking(
            query,
            sender_mode,
            mock_inventory,
            queued,
            batches,
            occupancy_by_outpoint,
        )
    })
    .await
    .map_err(|e| InventoryError::Task(e.to_string()))?
}

struct QueuedSummary {
    rows: Vec<ClaimRow>,
    total_count: i64,
    total_amount: u128,
}

fn scan_wallet_blocking(
    query: InventoryQuery,
    sender_mode: Option<String>,
    mock_inventory: i64,
    queued: QueuedSummary,
    batches: BTreeMap<i64, OccupiedBatch>,
    occupancy_by_outpoint: HashMap<String, i64>,
) -> Result<InventoryReport, InventoryError> {
    let rpc_client = CkbRpcClient::new(query.rpc.as_str());
    verify_network(&rpc_client).map_err(|e| InventoryError::Node(e.to_string()))?;
    let indexer = IndexerRpcClient::new(query.indexer.as_str());
    let tip = indexer
        .get_indexer_tip()
        .map_err(|e| InventoryError::Node(format!("get_indexer_tip failed: {e}")))?
        .ok_or_else(|| InventoryError::Node("indexer tip unavailable".into()))?;
    let tip_number: u64 = tip.block_number.into();
    let tip_hash = format!("0x{}", hex_encode(tip.block_hash.as_bytes()));

    // Observed node status for each in-flight batch at this read time.
    let mut batch_node_status: HashMap<i64, String> = HashMap::new();
    for b in batches.values() {
        if b.rejected_at.is_none() && (b.db_status == "batched" || b.db_status == "broadcast") {
            let status = match H256::from_str(b.tx_hash.trim_start_matches("0x")) {
                Ok(h) => map_node_tx_status(rpc_client.get_transaction(h)),
                Err(_) => "invalid_hash".to_string(),
            };
            batch_node_status.insert(b.batch_id, status);
        }
    }

    let mut available: Vec<CellEntry> = Vec::new();
    let mut ckb_capacities: Vec<u64> = Vec::new();
    let mut token_cells: Vec<LiveCell> = Vec::new();
    let mut plain_cells: Vec<LiveCell> = Vec::new();
    let mut candidate_cells: Vec<(CellEntry, OutPoint, CellOutput, Vec<u8>)> = Vec::new();
    let mut observed_occupied: HashMap<String, (u64, Option<u128>)> = HashMap::new();
    let mut lagged_spent_cells = 0usize;
    let mut unconfirmed_cells = 0usize;
    let mut skipped_cells = 0usize;

    let mut after: Option<json::JsonBytes> = None;
    loop {
        let search_key = SearchKey {
            script: json::Script::from(query.lock.clone()),
            script_type: ScriptType::Lock,
            script_search_mode: Some(SearchMode::Exact),
            filter: None,
            with_data: Some(true),
            group_by_transaction: None,
        };
        let page = indexer
            .get_cells(search_key, Order::Asc, 100.into(), after.clone())
            .map_err(|e| InventoryError::Node(format!("get_cells failed: {e}")))?;
        for cell in &page.objects {
            let outpoint = OutPoint::new_builder()
                .tx_hash(cell.out_point.tx_hash.pack())
                .index(cell.out_point.index.value())
                .build();
            let id = outpoint_id(&outpoint);
            let cap: u64 = cell.output.capacity.into();
            let block_number: u64 = cell.block_number.into();

            if block_number + query.min_confirmations > tip_number {
                unconfirmed_cells += 1;
                continue;
            }
            if let Some(batch_id) = occupancy_by_outpoint.get(&id) {
                let batch = &batches[batch_id];
                let data = cell
                    .output_data
                    .as_ref()
                    .map(|d| d.as_bytes())
                    .unwrap_or(&[]);
                let token_base = if batch.batch_asset == "cwbtc"
                    && is_cwbtc_type(cell.output.type_.as_ref())
                    && data.len() == 16
                {
                    Some(token_amount(data).unwrap_or(0))
                } else {
                    None
                };
                observed_occupied.insert(id, (cap, token_base));
                if batch.rejected_at.is_some() || batch.db_status == "confirmed" {
                    lagged_spent_cells += 1;
                }
                continue;
            }

            let data = cell
                .output_data
                .as_ref()
                .map(|d| d.as_bytes())
                .unwrap_or(&[]);
            let type_opt = cell.output.type_.as_ref();
            let valid = match query.asset {
                Asset::Ckb => type_opt.is_none() && data.is_empty(),
                Asset::Cwbtc => {
                    if type_opt.is_some() {
                        is_cwbtc_type(type_opt) && data.len() == 16
                    } else {
                        data.is_empty()
                    }
                }
            };
            if !valid {
                skipped_cells += 1;
                continue;
            }
            let output = CellOutput::from(cell.output.clone());
            let token_base = if type_opt.is_some() {
                token_amount(data).ok()
            } else {
                None
            };
            let entry = CellEntry {
                outpoint: format!("0x{id}"),
                capacity_shannons: cap,
                capacity_ckb: format_ckb(cap),
                token_base,
                token_cwbtc: token_base.map(format_cwbtc),
            };
            candidate_cells.push((entry, outpoint, output, data.to_vec()));
        }
        if page.objects.is_empty() || page.last_cursor.as_bytes().is_empty() {
            break;
        }
        let cursor = page.last_cursor;
        if after.as_ref() == Some(&cursor) {
            break;
        }
        after = Some(cursor);
    }

    // Node-side liveness + lock/type/data verification for unoccupied candidates.
    let mut failed_live = 0usize;
    for (entry, outpoint, output, data) in candidate_cells {
        let is_token = output.type_().to_opt().is_some();
        let live = rpc_client
            .get_live_cell(
                json::OutPoint {
                    tx_hash: outpoint.tx_hash().unpack(),
                    index: {
                        let idx: u32 = outpoint.index().unpack();
                        idx.into()
                    },
                },
                true,
            )
            .ok()
            .filter(|s| s.status == "live");
        let verified = live.and_then(|s| s.cell).is_some_and(|info| {
            let node_output = CellOutput::from(info.output);
            let node_data = info
                .data
                .map(|d| d.content.into_bytes())
                .unwrap_or_default();
            node_output.lock() == query.lock
                && node_output.capacity() == output.capacity()
                && if is_token {
                    node_output.type_().to_opt().as_ref() == Some(&cwbtc_type_script())
                        && node_data.as_ref() == data.as_slice()
                } else {
                    node_output.type_().is_none() && node_data.is_empty()
                }
        });
        if !verified {
            failed_live += 1;
            continue;
        }
        let cap = entry.capacity_shannons;
        if entry.token_base.is_some() {
            token_cells.push(LiveCell {
                output: output.clone(),
                output_data: Bytes::from(data.clone()),
                out_point: outpoint.clone(),
                block_number: 0,
                tx_index: 0,
            });
        } else {
            ckb_capacities.push(cap);
            plain_cells.push(LiveCell {
                output: output.clone(),
                output_data: Bytes::new(),
                out_point: outpoint.clone(),
                block_number: 0,
                tx_index: 0,
            });
        }
        available.push(entry);
    }

    if failed_live > 0 && available.is_empty() {
        // Candidates existed in the indexer, but every one failed node
        // verification: surface node/indexer inconsistency instead of
        // reporting a false zero balance.
        return Err(InventoryError::Node(format!(
            "all {failed_live} candidate wallet cells failed get_live_cell verification"
        )));
    }

    let available_plain_ckb_cells = plain_cells.len();
    let available_token_cells = token_cells.len();
    let available_capacity_shannons: u64 = available.iter().map(|c| c.capacity_shannons).sum();
    let available_token_base: u128 = available.iter().filter_map(|c| c.token_base).sum();

    let mut in_flight_reports = Vec::new();
    let mut in_flight_cells = 0usize;
    let mut in_flight_capacity = 0u64;
    let mut in_flight_capacity_unknown = 0usize;
    let mut in_flight_output_capacity = 0u64;
    let mut in_flight_token = 0u128;
    let mut rejected_cells = 0usize;
    let mut rejected_capacity = 0u64;
    let mut rejected_capacity_unknown = 0usize;
    let mut rejected_token = 0u128;
    let mut rejected_batch_count = 0i64;

    for b in batches.values() {
        if b.batch_asset != query.asset.as_str() {
            continue;
        }
        let is_rejected = b.rejected_at.is_some();
        if is_rejected {
            rejected_batch_count += 1;
        }
        let is_in_flight = !is_rejected && (b.db_status == "batched" || b.db_status == "broadcast");
        if !is_in_flight && !is_rejected {
            continue;
        }
        // Once the indexer catches up, spent inputs disappear from get_cells.
        // Decode the persisted signed tx so the batch's exact output capacity
        // and cWBTC token input total (outputs == inputs by conservation)
        // are still reported instead of silently dropping to zero.
        let (tx_out_cap, tx_token) = tx_output_totals(&b.tx_hex).unwrap_or((0, 0));
        let mut entries = Vec::new();
        let mut unseen = 0usize;
        let mut observed_token = 0u128;
        for (hash, idx) in &b.inputs {
            let id = format!("{}:{idx}", hex_encode(hash));
            let observed = observed_occupied.get(&id).copied();
            let (cap, token) = observed.unwrap_or((0, None));
            if observed.is_none() {
                unseen += 1;
            }
            observed_token += token.unwrap_or(0);
            if is_rejected {
                rejected_cells += 1;
                rejected_capacity += cap;
                rejected_token += token.unwrap_or(0);
            } else {
                in_flight_cells += 1;
                in_flight_capacity += cap;
            }
            entries.push(CellEntry {
                outpoint: format!("0x{}:{idx}", hex_encode(hash)),
                capacity_shannons: cap,
                capacity_ckb: format_ckb(cap),
                token_base: token,
                token_cwbtc: token.map(format_cwbtc),
            });
        }
        let batch_token = if b.batch_asset == "cwbtc" && unseen > 0 {
            observed_token.max(tx_token)
        } else {
            observed_token
        };
        if is_rejected {
            rejected_capacity_unknown += unseen;
            rejected_token += batch_token - observed_token;
        } else {
            in_flight_capacity_unknown += unseen;
            if unseen > 0 {
                in_flight_output_capacity += tx_out_cap;
            }
            in_flight_token += batch_token;
        }
        if is_in_flight {
            in_flight_reports.push(InFlightBatch {
                batch_id: b.batch_id,
                tx_hash: b.tx_hash.clone(),
                db_status: b.db_status.clone(),
                node_status: batch_node_status
                    .get(&b.batch_id)
                    .cloned()
                    .unwrap_or_else(|| "not_queried".into()),
                claim_count: b.claim_count,
                occupied_inputs: entries,
            });
        }
    }

    let QueuedSummary {
        rows: queued,
        total_count: queued_claims,
        total_amount: queued_amount,
    } = queued;
    let batch_candidate_claims = queued.len();
    let max_fundable = match query.asset {
        Asset::Ckb => {
            let outputs =
                recipient_outputs(&queued).map_err(|e| InventoryError::Node(e.to_string()))?;
            let out_totals: Vec<u64> = outputs.iter().map(|o| o.capacity().unpack()).collect();
            select_fundable_run(
                &out_totals,
                &ckb_capacities,
                CKB_PROVISIONAL_FEE_SHANNONS,
                MIN_OCCUPIED_CAPACITY,
            )
            .map(|(s, k, _)| k - s)
            .unwrap_or(0)
        }
        Asset::Cwbtc => select_cwbtc_prefix(&queued, &token_cells, &plain_cells),
    };

    let mut stop_reasons = Vec::new();
    if sender_mode.as_deref() == Some(crate::SENDER_MODE_MOCK) || mock_inventory > 0 {
        stop_reasons.push("database_is_local_mock_not_real_wallet_db".into());
    }
    if queued.is_empty() {
        stop_reasons.push("no_queued_claims".into());
    }
    if available.is_empty() && in_flight_cells > 0 {
        stop_reasons.push("all_wallet_inputs_occupied_by_in_flight_batches".into());
    }
    if max_fundable == 0 && !queued.is_empty() {
        match query.asset {
            Asset::Ckb => {
                if available.is_empty() {
                    stop_reasons.push("no_available_ckb_cells_replenish_same_wallet".into());
                } else {
                    stop_reasons.push("insufficient_ckb_for_outputs_min_change_and_fee".into());
                }
            }
            Asset::Cwbtc => {
                if available_token_base < CWBTC_CLAIM_BASE as u128 {
                    stop_reasons.push("insufficient_cwbtc_token_balance_replenish_token".into());
                }
                if available_token_base >= CWBTC_CLAIM_BASE as u128 {
                    stop_reasons.push("insufficient_ckb_capacity_for_recipients_token_change_plain_change_and_fee".into());
                }
            }
        }
    } else if max_fundable > 0 && max_fundable < queued_claims as usize {
        stop_reasons
            .push("queued_backlog_exceeds_current_fundable_prefix_partial_batch_only".into());
    }
    if !in_flight_reports.is_empty() {
        stop_reasons.push("in_flight_batches_hold_occupancy_until_confirmed_never_reuse".into());
    }
    if in_flight_capacity_unknown > 0 {
        stop_reasons.push(
            "in_flight_input_capacity_not_in_caught_up_indexer_see_tx_hex_outputs_plus_fee".into(),
        );
    }
    if unconfirmed_cells > 0 {
        stop_reasons.push("unconfirmed_cells_wait_min_confirmations_and_indexer_tip".into());
    }
    if skipped_cells > 0 {
        stop_reasons.push("foreign_or_malformed_cells_excluded_from_inventory".into());
    }
    if rejected_cells > 0 {
        stop_reasons.push("rejected_batch_occupancy_kept_for_manual_review".into());
    }

    Ok(InventoryReport {
        asset: query.asset.as_str().to_string(),
        wallet_address: query.wallet_address,
        lock_script_hash: format!("0x{}", hex_encode(query.lock.calc_script_hash().as_slice())),
        sender_mode,
        read_at_unix: query.read_at_unix,
        chain: crate::pudge::PUDGE_CHAIN_NAME.to_string(),
        indexer_tip_block: tip_number,
        indexer_tip_hash: tip_hash,
        min_confirmations: query.min_confirmations,
        max_fee_shannons: query.max_fee_shannons,
        max_fee_ckb: format_ckb(query.max_fee_shannons),
        max_recipients: query.max_recipients,
        queued_claims,
        batch_candidate_claims,
        queued_amount_base: queued_amount.to_string(),
        queued_amount_display: match query.asset {
            Asset::Ckb => format!("{queued_amount} CKB"),
            Asset::Cwbtc => format!("{} cWBTC", format_cwbtc(queued_amount)),
        },
        available_cells: available,
        available_plain_ckb_cells,
        available_token_cells,
        available_capacity_shannons,
        available_capacity_ckb: format_ckb(available_capacity_shannons),
        available_token_base,
        available_token_cwbtc: format_cwbtc(available_token_base),
        in_flight_batches: in_flight_reports,
        in_flight_cells,
        in_flight_capacity_shannons: in_flight_capacity,
        in_flight_capacity_unknown_cells: in_flight_capacity_unknown,
        in_flight_output_capacity_shannons: in_flight_output_capacity,
        in_flight_token_base: in_flight_token,
        rejected_batch_count,
        rejected_occupied_cells: rejected_cells,
        rejected_occupied_capacity_shannons: rejected_capacity,
        rejected_occupied_capacity_unknown_cells: rejected_capacity_unknown,
        rejected_occupied_token_base: rejected_token,
        lagged_spent_cells,
        unconfirmed_cells,
        skipped_cells,
        max_fundable_queued_claims: max_fundable,
        stop_reasons,
    })
}

/// Decode a persisted signed molecule transaction's output capacity sum and
/// cWBTC token output sum. By CKB conservation, a transfer's token outputs
/// (recipients + change) equal its token inputs; total input capacity is
/// `outputs + fee`.
fn tx_output_totals(tx_hex: &[u8]) -> Option<(u64, u128)> {
    let view = ckb_types::packed::Transaction::from_slice(tx_hex)
        .ok()?
        .into_view();
    let mut capacity = 0u64;
    let mut token = 0u128;
    for (output, data) in view.outputs().into_iter().zip(view.outputs_data()) {
        capacity = capacity.checked_add(output.capacity().unpack())?;
        if output.type_().to_opt().as_ref() == Some(&cwbtc_type_script())
            && data.raw_data().len() == 16
        {
            token += token_amount(data.raw_data().as_ref()).ok()?;
        }
    }
    Some((capacity, token))
}

fn is_cwbtc_type(t: Option<&json::Script>) -> bool {
    t.is_some_and(|t| {
        t.code_hash == cwbtc_code_hash()
            && t.hash_type == json::ScriptHashType::Type
            && t.args.as_bytes() == cwbtc_type_script().args().raw_data().as_ref()
    })
}

fn map_node_tx_status(
    res: Result<Option<json::TransactionWithStatusResponse>, ckb_sdk::rpc::RpcError>,
) -> String {
    match res {
        Ok(Some(r)) => match r.tx_status.status {
            json::Status::Committed => "confirmed".into(),
            json::Status::Pending | json::Status::Proposed => "accepted".into(),
            json::Status::Rejected => "rejected".into(),
            json::Status::Unknown => "not_found".into(),
        },
        Ok(None) => "not_found".into(),
        Err(_) => "unclear".into(),
    }
}

/// Format shannons as a decimal CKB string with 8 fractional digits.
pub fn format_ckb(shannons: u64) -> String {
    format!("{}.{:08}", shannons / CKB_SHANNONS, shannons % CKB_SHANNONS)
}

/// Format 8-decimal base units as a decimal cWBTC string.
pub fn format_cwbtc(base: u128) -> String {
    format!(
        "{}.{:08}",
        base / CWBTC_BASE_UNIT as u128,
        base % CWBTC_BASE_UNIT as u128
    )
}

/// cWBTC per-recipient capacity requirement in shannons (architecture §5).
pub const fn cwbtc_recipient_capacity() -> u64 {
    RECIPIENT_CAPACITY_SHANNONS
}

/// Minimum capacity of a cWBTC token change output (16-byte xUDT data).
pub const fn cwbtc_token_change_min() -> u64 {
    CWBTC_TOKEN_CHANGE_MIN_SHANNONS
}

/// Conservative plain-CKB + fee allowance per cWBTC batch used by
/// `select_cwbtc_prefix` (61 CKB plain change minimum + 2,000 shannons).
pub const fn cwbtc_plain_change_and_fee_allowance() -> u64 {
    MIN_OCCUPIED_CAPACITY + CWBTC_PREFIX_FEE_ALLOWANCE_SHANNONS
}
