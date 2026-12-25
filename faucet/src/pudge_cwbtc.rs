//! Real Pudge cWBTC batch construction and signing (docs/architecture.md
//! §5–§7; parameters and on-chain evidence in docs/verification-cwbtc.md).
//!
//! Built on the accepted ckb-sdk 5.1.0 high-level `SudtTransactionBuilder`:
//!   * Fixed Pudge cWBTC xUDT type script (code_hash `0x25c29dc3…0975bb`,
//!     `hash_type = type`, 36-byte args = owner lock hash + `0x00000000`)
//!     and its code cell dep (`0xbf6fb538…#0`, `dep_type = code`).
//!   * Every recipient output carries exactly 100 cWBTC (`100 × 10^8` base
//!     units as 16-byte little-endian data) and 200 CKB of occupied capacity.
//!   * Both token cells and plain CKB capacity/fee cells come ONLY from the
//!     dedicated cWBTC hot wallet (which must differ from the native CKB hot
//!     wallet). Candidates are filtered by confirmation depth, cross-checked
//!     live on the node, and skip every outpoint already occupied in SQLite.
//!   * The builder can only pick from the pre-verified cell set supplied to
//!     its `InputIterator` via `VerifiedCellCollector`. After signing, every
//!     actual input in the final transaction is checked against that set and
//!     becomes an `OccupiedInput`, so SQLite occupancy matches the signed
//!     transaction's inputs one-to-one.
//!   * Token conservation, both change outputs (token change + plain CKB
//!     capacity change), recipient lock/type/capacity and the fee cap are
//!     re-validated on the signed bytes before anything is persisted.
//!
//! Persistence-before-broadcast, spaced replay of the exact persisted bytes,
//! rejection classification and confirmation tracking are owned unchanged by
//! `sender::Sender`; `PudgeRealEngine` simply routes CKB claims to
//! `pudge::PudgeEngine` and cWBTC claims to `PudgeCwbtcEngine`.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use ckb_jsonrpc_types as json;
use ckb_sdk::{
    constants::SIGHASH_TYPE_HASH,
    rpc::{
        ckb_indexer::{Order, ScriptType, SearchKey, SearchMode},
        CkbRpcClient, IndexerRpcClient,
    },
    traits::{CellCollector, CellCollectorError, CellQueryOptions, LiveCell},
    transaction::{
        builder::{sudt::SudtTransactionBuilder, CkbTransactionBuilder},
        handler::{sudt::SudtHandler, HandlerContexts},
        input::InputIterator,
        signer::{SignContexts, TransactionSigner},
        TransactionBuilderConfiguration,
    },
    Address as SdkAddress, AddressPayload, NetworkInfo, NetworkType, ScriptId,
};
use ckb_types::{
    bytes::Bytes,
    core::{DepType, ScriptHashType, TransactionView},
    packed::{CellDep, CellOutput, OutPoint, Script},
    prelude::*,
    H256,
};
use secp256k1::SecretKey;

use crate::engine::{BuiltTx, EngineError, OccupiedInput, TxEngine};
use crate::pudge::{
    estimate_cycles, fee_for_weight, hex_encode, load_secrets, lock_to_address,
    new_indexer_client, new_rpc_client, occupied_outpoints, outpoint_id, tx_weight, verify_network,
    PudgeConfig, PudgeEngine, PudgeError, CKB_SHANNONS, FEE_MARGIN_SHANNONS,
    MAX_CONSECUTIVE_LIVENESS_RPC_ERRORS, MIN_OCCUPIED_CAPACITY, RPC_TIMEOUT,
};
use crate::{Asset, ClaimRow, FaucetState, CWBTC_CLAIM_BASE};

/// Pudge cWBTC xUDT type script parameters (verified in
/// `docs/verification-cwbtc.md` §2 against both the official faucet and an
/// on-chain cWBTC transfer).
pub const CWBTC_CODE_HASH: &str =
    "0x25c29dc317811a6f6f3985a7a9ebc4838bd388d19d0feeecf0bcd60f6c0975bb";
pub const CWBTC_ARGS: &str =
    "0x9a1086531ed6dc69e0bd44cef5278e03faf3015b31aff60b08fb87663ce8507100000000";
pub const CWBTC_DEP_TX: &str =
    "0xbf6fb538763efec2a70a6a3dcb7242787087e1030c4e7d86585bc63a9d337f5f";
pub const CWBTC_DEP_INDEX: u32 = 0;

/// Fixed 200 CKB capacity reserved for each recipient output (existing
/// faucet configuration; minimum occupied capacity for 16B xUDT data is
/// 146 CKB).
pub const RECIPIENT_CAPACITY_SHANNONS: u64 = 200 * CKB_SHANNONS;

pub fn cwbtc_code_hash() -> H256 {
    H256::from_str(CWBTC_CODE_HASH.trim_start_matches("0x")).expect("valid constant")
}

fn cwbtc_args() -> Bytes {
    let hex = CWBTC_ARGS.trim_start_matches("0x");
    let mut out = Vec::with_capacity(hex.len() / 2);
    let mut i = 0;
    while i < hex.len() {
        out.push(u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex constant"));
        i += 2;
    }
    Bytes::from(out)
}

pub fn cwbtc_type_script() -> Script {
    Script::new_builder()
        .code_hash(cwbtc_code_hash().pack())
        .hash_type(ScriptHashType::Type)
        .args(cwbtc_args().pack())
        .build()
}

pub fn cwbtc_script_id() -> ScriptId {
    ScriptId::new_type(cwbtc_code_hash())
}

pub fn cwbtc_cell_dep() -> CellDep {
    CellDep::new_builder()
        .out_point(
            OutPoint::new_builder()
                .tx_hash(
                    H256::from_str(CWBTC_DEP_TX.trim_start_matches("0x"))
                        .expect("valid dep tx hash")
                        .pack(),
                )
                .index(CWBTC_DEP_INDEX)
                .build(),
        )
        .dep_type(DepType::Code)
        .build()
}

/// Read the 16-byte little-endian token amount from a cWBTC cell's data.
pub fn token_amount(data: &[u8]) -> Result<u128, PudgeError> {
    if data.len() != 16 {
        return Err(PudgeError::InvalidRecipient(format!(
            "cWBTC cell data must be exactly 16 bytes, got {}",
            data.len()
        )));
    }
    Ok(u128::from_le_bytes(data.try_into().expect("16 bytes")))
}

/// Validate queued cWBTC claims into recipient outputs: standard Pudge
/// secp256k1 sighash lock, full cWBTC type script, 16-byte LE `100 × 10^8`
/// data, and 200 CKB capacity (>= the 146 CKB occupied capacity).
pub fn cwbtc_recipient_outputs(claims: &[ClaimRow]) -> Result<Vec<CellOutput>, PudgeError> {
    let mut outs = Vec::with_capacity(claims.len());
    for c in claims {
        if c.asset != "cwbtc" {
            return Err(PudgeError::InvalidRecipient(format!(
                "claim {} is asset {:?}, cWBTC engine sends cWBTC only",
                c.id, c.asset
            )));
        }
        if c.amount_base != CWBTC_CLAIM_BASE {
            return Err(PudgeError::InvalidRecipient(format!(
                "claim {} amount_base {} != {CWBTC_CLAIM_BASE}",
                c.id, c.amount_base
            )));
        }
        let hash_type = ScriptHashType::try_from(c.lock_hash_type as u8).map_err(|_| {
            PudgeError::InvalidRecipient(format!("claim {} has invalid lock hash_type", c.id))
        })?;
        if hash_type != ScriptHashType::Type
            || c.lock_code_hash.as_slice() != SIGHASH_TYPE_HASH.as_bytes()
            || c.lock_args.len() != 20
        {
            return Err(PudgeError::InvalidRecipient(format!(
                "claim {} is not a standard Pudge secp256k1 sighash lock",
                c.id
            )));
        }
        let code_hash = <[u8; 32]>::try_from(&c.lock_code_hash[..]).map_err(|_| {
            PudgeError::InvalidRecipient(format!("claim {} has invalid lock code_hash", c.id))
        })?;
        let lock = Script::new_builder()
            .code_hash(code_hash.pack())
            .hash_type(hash_type)
            .args(Bytes::from(c.lock_args.clone()).pack())
            .build();
        let output = CellOutput::new_builder()
            .lock(lock)
            .type_(Some(cwbtc_type_script()).pack())
            .capacity(RECIPIENT_CAPACITY_SHANNONS)
            .build();
        let occupied = output
            .occupied_capacity(ckb_types::core::Capacity::bytes(16).expect("16 bytes"))
            .map_err(|e| {
                PudgeError::InvalidRecipient(format!("claim {} occupied capacity: {e}", c.id))
            })?;
        let cap: u64 = output.capacity().unpack();
        if cap < occupied.as_u64() {
            return Err(PudgeError::InvalidRecipient(format!(
                "claim {} 200 CKB capacity below occupied capacity {}",
                c.id,
                occupied.as_u64()
            )));
        }
        outs.push(output);
    }
    Ok(outs)
}

/// In-memory `CellCollector` over the already-verified cells of the
/// dedicated cWBTC hot wallet. `SudtTransactionBuilder` first pulls cells
/// matching the cWBTC type script (token pass), then plain type-less,
/// empty-data cells (CKB capacity/fee pass). Because ONLY the pre-verified,
/// unoccupied cells of this wallet are exposed here, no third-party or
/// already-occupied outpoint can ever enter the transaction.
#[derive(Clone, Default)]
struct VerifiedCellCollector {
    token_cells: Vec<LiveCell>,
    plain_cells: Vec<LiveCell>,
    /// Outpoints already yielded by THIS iterator (including clones used by
    /// the SDK's token pass), mirroring `DefaultCellCollector`'s
    /// `apply_changes` semantics so a cell is never yielded twice.
    served: HashSet<String>,
}

#[async_trait]
impl CellCollector for VerifiedCellCollector {
    async fn collect_live_cells_async(
        &mut self,
        query: &CellQueryOptions,
        apply_changes: bool,
    ) -> Result<(Vec<LiveCell>, u64), CellCollectorError> {
        let source: &[LiveCell] = match &query.secondary_script {
            Some(ts) if *ts == cwbtc_type_script() => &self.token_cells,
            None => &self.plain_cells,
            Some(_) => &[],
        };
        let mut cells = Vec::new();
        let mut total = 0u64;
        for cell in source {
            let id = outpoint_id(&cell.out_point);
            if apply_changes && !self.served.insert(id) {
                continue;
            }
            let cap: u64 = cell.output.capacity().unpack();
            total += cap;
            cells.push(cell.clone());
        }
        Ok((cells, total))
    }

    fn lock_cell(&mut self, _out_point: OutPoint, _tip_block_number: u64) -> Result<(), CellCollectorError> {
        Ok(())
    }

    fn apply_tx(&mut self, _tx: ckb_types::packed::Transaction, _tip_block_number: u64) -> Result<(), CellCollectorError> {
        Ok(())
    }

    fn reset(&mut self) {}
}

/// Independent post-build verification of the signed cWBTC transaction:
/// cell deps, every recipient output (lock / type / 200 CKB / exact amount),
/// token conservation, token change, plain CKB capacity change and fee cap.
/// Returns the measured fee in shannons.
pub fn validate_cwbtc_tx(
    tx: &TransactionView,
    sender_lock: &Script,
    claims: &[ClaimRow],
    cells_by_outpoint: &BTreeMap<String, LiveCell>,
    max_fee_shannons: u64,
) -> Result<u64, PudgeError> {
    if !tx.cell_deps().into_iter().any(|d| d == cwbtc_cell_dep()) {
        return Err(PudgeError::Internal(
            "signed cWBTC tx is missing the verified cWBTC code cell dep".into(),
        ));
    }
    let expected_recipients = cwbtc_recipient_outputs(claims)?;
    let mut remaining = expected_recipients.len();
    let mut recipient_token_total: u128 = 0;
    let mut token_change: Option<u128> = None;
    let mut capacity_change: Option<u64> = None;
    let mut output_capacity: u64 = 0;

    let mut matched_flags = vec![false; expected_recipients.len()];
    for (output, data) in tx.outputs().into_iter().zip(tx.outputs_data()) {
        let cap: u64 = output.capacity().unpack();
        output_capacity = output_capacity
            .checked_add(cap)
            .ok_or_else(|| PudgeError::Internal("output capacity overflow".into()))?;
        let matched_recipient = expected_recipients
            .iter()
            .enumerate()
            .position(|(idx, r)| {
                !matched_flags[idx]
                    && r.lock() == output.lock()
                    && r.type_() == output.type_()
                    && r.capacity() == output.capacity()
            });
        if let Some(idx) = matched_recipient {
            if token_amount(data.raw_data().as_ref())?
                != (claims[idx].amount_base as u128)
            {
                return Err(PudgeError::InvalidRecipient(format!(
                    "recipient output {idx} token amount mismatch"
                )));
            }
            matched_flags[idx] = true;
            recipient_token_total += claims[idx].amount_base as u128;
            remaining -= 1;
            continue;
        }

        if output.lock() != *sender_lock {
            return Err(PudgeError::Internal(format!(
                "unexpected output lock {0} not belonging to cWBTC wallet or recipients",
                lock_to_address(&output.lock())
            )));
        }
        match output.type_().to_opt() {
            Some(ts) if ts == cwbtc_type_script() => {
                if token_change.is_some() {
                    return Err(PudgeError::Internal("multiple token change outputs".into()));
                }
                let change = token_amount(data.raw_data().as_ref())?;
                if cap < MIN_OCCUPIED_CAPACITY {
                    return Err(PudgeError::Internal(format!(
                        "token change capacity {cap} below {MIN_OCCUPIED_CAPACITY}"
                    )));
                }
                token_change = Some(change);
            }
            None => {
                if !data.raw_data().is_empty() {
                    return Err(PudgeError::Internal(
                        "plain CKB change output carries non-empty data".into(),
                    ));
                }
                if capacity_change.is_some() {
                    return Err(PudgeError::Internal("multiple CKB capacity change outputs".into()));
                }
                if cap < MIN_OCCUPIED_CAPACITY {
                    return Err(PudgeError::Internal(format!(
                        "CKB change capacity {cap} below occupied minimum {MIN_OCCUPIED_CAPACITY}"
                    )));
                }
                capacity_change = Some(cap);
            }
            Some(_) => {
                return Err(PudgeError::Internal(
                    "unexpected foreign type script in cWBTC tx output".into(),
                ))
            }
        }
    }

    if remaining != 0 {
        return Err(PudgeError::Internal(format!(
            "{remaining} recipient outputs missing from signed cWBTC tx"
        )));
    }

    // Every actual input must come from the verified, unoccupied wallet cell
    // set, and no outpoint may be spent twice.
    let mut seen = HashSet::new();
    let mut input_capacity: u64 = 0;
    let mut input_token: u128 = 0;
    for input in tx.inputs().into_iter() {
        let op = input.previous_output();
        let id = outpoint_id(&op);
        if !seen.insert(id.clone()) {
            return Err(PudgeError::Internal(format!("duplicate input {id}")));
        }
        let cell = cells_by_outpoint.get(&id).ok_or_else(|| {
            PudgeError::Internal(format!("signed tx spends unverified/foreign input {id}"))
        })?;
        if cell.output.lock() != *sender_lock {
            return Err(PudgeError::Internal(format!("input {id} lock mismatch")));
        }
        let cap: u64 = cell.output.capacity().unpack();
        input_capacity += cap;
        if cell.output.type_().to_opt().as_ref() == Some(&cwbtc_type_script()) {
            input_token += token_amount(cell.output_data.as_ref())?;
        }
    }

    let token_change = token_change.unwrap_or(0);
    if input_token != recipient_token_total + token_change {
        return Err(PudgeError::Internal(format!(
            "token conservation broken: inputs {input_token} != recipients {recipient_token_total} + change {token_change}"
        )));
    }
    if capacity_change.is_none() {
        return Err(PudgeError::Internal("missing CKB capacity change output".into()));
    }
    let fee = input_capacity.checked_sub(output_capacity).ok_or_else(|| {
        PudgeError::Internal("output capacity exceeds input capacity".into())
    })?;
    if fee > max_fee_shannons {
        return Err(PudgeError::FeeTooHigh {
            fee,
            cap: max_fee_shannons,
        });
    }
    Ok(fee)
}

/// Pure construction + signing + validation of one cWBTC batch transaction
/// via ckb-sdk 5.1.0 `SudtTransactionBuilder`. When `rpc` is `Some`, cycles
/// are estimated through the node to size the fee; offline tests pass `None`.
pub fn build_signed_cwbtc_tx(
    sender_lock: &Script,
    key: &SecretKey,
    rpc: Option<&CkbRpcClient>,
    mut token_cells: Vec<LiveCell>,
    mut plain_cells: Vec<LiveCell>,
    claims: &[ClaimRow],
    max_fee_shannons: u64,
) -> Result<Option<BuiltTx>, PudgeError> {
    let recipients = cwbtc_recipient_outputs(claims)?;
    if recipients.is_empty() {
        return Ok(None);
    }
    token_cells.sort_by_key(|c| {
        (
            token_amount(c.output_data.as_ref()).unwrap_or(0),
            outpoint_id(&c.out_point),
        )
    });
    plain_cells.sort_by_key(|c| {
        let cap: u64 = c.output.capacity().unpack();
        (cap, outpoint_id(&c.out_point))
    });

    let mut cells_by_outpoint = BTreeMap::new();
    for c in token_cells.iter().chain(plain_cells.iter()) {
        cells_by_outpoint.insert(outpoint_id(&c.out_point), c.clone());
    }

    let network_info = NetworkInfo::new(NetworkType::Testnet, "https://testnet.ckb.dev".into());
    let privkey: H256 = H256::from_slice(&key.secret_bytes()).expect("32-byte key");
    let mut fee_rate = 1000u64;
    let mut bumped = false;

    loop {
        let mut configuration = TransactionBuilderConfiguration::new_with_network(network_info.clone())
            .map_err(|e| PudgeError::Internal(format!("builder config: {e}")))?;
        configuration.fee_rate = fee_rate;
        configuration
            .script_handlers
            .push(Box::new(SudtHandler::new_with_customize(
                vec![cwbtc_cell_dep()],
                cwbtc_script_id(),
            )));
        let collector = VerifiedCellCollector {
            token_cells: token_cells.clone(),
            plain_cells: plain_cells.clone(),
            served: HashSet::new(),
        };
        let input_iter =
            InputIterator::new_with_cell_collector(vec![sender_lock.clone()], Box::new(collector));
        let mut builder =
            SudtTransactionBuilder::new(configuration, input_iter, sender_lock.clone(), false)
                .map_err(|e| PudgeError::Internal(format!("SudtTransactionBuilder::new: {e}")))?;
        builder.set_sudt_type_script(cwbtc_type_script());
        for (claim, output) in claims.iter().zip(&recipients) {
            let data: Bytes = (claim.amount_base as u128).to_le_bytes().to_vec().into();
            builder.add_output_and_data(output.clone(), data.pack());
        }

        let mut tx_groups = match builder.build(&HandlerContexts::default()) {
            Ok(groups) => groups,
            Err(ckb_sdk::tx_builder::TxBuilderError::BalanceCapacity(
                ckb_sdk::tx_builder::BalanceTxCapacityError::CapacityNotEnough(_),
            )) => return Ok(None),
            Err(e) => {
                return Err(PudgeError::Internal(format!(
                    "SudtTransactionBuilder::build: {e}"
                )))
            }
        };
        TransactionSigner::new(&network_info)
            .sign_transaction(
                &mut tx_groups,
                &SignContexts::new_sighash_h256(vec![privkey.clone()]).map_err(|e| {
                    PudgeError::Internal(format!("sighash signer context: {e}"))
                })?,
            )
            .map_err(|e| PudgeError::Internal(format!("sign cWBTC tx: {e}")))?;
        let signed = tx_groups.get_tx_view().clone();

        let cycles = match rpc {
            Some(client) => estimate_cycles(client, &signed)?,
            None => 0,
        };
        let size = signed.data().as_bytes().len();
        let weight_fee = fee_for_weight(tx_weight(size, cycles));
        let input_capacity: u64 = signed
            .inputs()
            .into_iter()
            .filter_map(|i| cells_by_outpoint.get(&outpoint_id(&i.previous_output())))
            .map(|c| {
                let cap: u64 = c.output.capacity().unpack();
                cap
            })
            .sum();
        let output_capacity: u64 = signed
            .outputs()
            .into_iter()
            .map(|o| {
                let c: u64 = o.capacity().unpack();
                c
            })
            .sum();
        let actual_fee = input_capacity.saturating_sub(output_capacity);
        let target_fee = weight_fee.saturating_add(FEE_MARGIN_SHANNONS);
        if actual_fee < target_fee && !bumped {
            // At 1000 shannons/KB the SDK fee equals the unsigned size. Raise
            // the rate once so the final fee also covers the signed witness
            // size, cycle weight and the standard 1000-shannon safety margin.
            fee_rate = target_fee.saturating_mul(1000).div_ceil(size.max(1) as u64);
            bumped = true;
            continue;
        }
        if actual_fee < weight_fee {
            return Err(PudgeError::Internal(format!(
                "fee {actual_fee} below node weight fee {weight_fee}"
            )));
        }

        validate_cwbtc_tx(
            &signed,
            sender_lock,
            claims,
            &cells_by_outpoint,
            max_fee_shannons,
        )?;

        let inputs = signed
            .inputs()
            .into_iter()
            .map(|i| {
                let op = i.previous_output();
                let mut hash = [0u8; 32];
                hash.copy_from_slice(op.tx_hash().as_slice());
                let index: u32 = op.index().unpack();
                OccupiedInput {
                    tx_hash: hash.to_vec(),
                    output_index: index as i64,
                }
            })
            .collect();
        return Ok(Some(BuiltTx {
            claim_ids: claims.iter().map(|c| c.id).collect(),
            tx_hash: format!("0x{}", hex_encode(&signed.hash().as_bytes())),
            tx_hex: signed.data().as_bytes().to_vec(),
            inputs,
        }));
    }
}

// ---------------------------------------------------------------------------
// Online candidate selection (indexer + confirmation depth + occupancy + node)
// ---------------------------------------------------------------------------

struct PudgeCwbtcInner {
    rpc: String,
    indexer: String,
    client: CkbRpcClient,
    indexer_client: IndexerRpcClient,
    key: SecretKey,
    lock: Script,
    max_fee_shannons: u64,
    min_confirmations: u64,
}

impl PudgeCwbtcInner {
    fn connect(cfg: &PudgeConfig, secrets_path: &Path) -> Result<Self, PudgeError> {
        let client = new_rpc_client(&cfg.rpc, RPC_TIMEOUT)?;
        verify_network(&client)?;
        let indexer_client = new_indexer_client(&cfg.indexer, RPC_TIMEOUT)?;
        let secrets = load_secrets(secrets_path)?;
        Ok(Self {
            rpc: cfg.rpc.clone(),
            indexer: cfg.indexer.clone(),
            client,
            indexer_client,
            key: secrets.key,
            lock: secrets.lock,
            max_fee_shannons: cfg.max_fee_shannons,
            min_confirmations: cfg.min_confirmations,
        })
    }

    /// Confirmed, unoccupied live cells of the dedicated cWBTC wallet:
    /// either exact cWBTC xUDT cells with 16-byte data, or plain CKB cells
    /// (no type, empty data). Every candidate is verified with `get_live_cell`.
    fn live_candidates(
        &self,
        occupied: &HashSet<String>,
    ) -> Result<(Vec<LiveCell>, Vec<LiveCell>), PudgeError> {
        let indexer = &self.indexer_client;
        let tip = indexer
            .get_indexer_tip()
            .map_err(|e| PudgeError::NodeUnavailable(format!("get_indexer_tip failed: {e}")))?
            .ok_or_else(|| PudgeError::NodeUnavailable("indexer tip unavailable".into()))?;
        let tip_number: u64 = tip.block_number.into();
        let mut token_cells = Vec::new();
        let mut plain_cells = Vec::new();
        let mut after: Option<json::JsonBytes> = None;
        loop {
            let search_key = SearchKey {
                script: json::Script::from(self.lock.clone()),
                script_type: ScriptType::Lock,
                script_search_mode: Some(SearchMode::Exact),
                filter: None,
                with_data: Some(true),
                group_by_transaction: None,
            };
            let page = indexer
                .get_cells(search_key, Order::Asc, 100.into(), after.clone())
                .map_err(|e| PudgeError::NodeUnavailable(format!("get_cells failed: {e}")))?;
            for cell in &page.objects {
                let block_number: u64 = cell.block_number.into();
                if block_number + self.min_confirmations > tip_number {
                    continue;
                }
                let outpoint = OutPoint::new_builder()
                    .tx_hash(cell.out_point.tx_hash.pack())
                    .index(cell.out_point.index.value())
                    .build();
                if occupied.contains(&outpoint_id(&outpoint)) {
                    continue;
                }
                let data = cell
                    .output_data
                    .as_ref()
                    .map(|d| d.as_bytes())
                    .unwrap_or(&[]);
                let live = LiveCell {
                    output: cell.output.clone().into(),
                    output_data: Bytes::from(data.to_vec()),
                    out_point: outpoint,
                    block_number,
                    tx_index: cell.tx_index.into(),
                };
                match cell.output.type_.as_ref() {
                    Some(t) if t.code_hash == cwbtc_code_hash()
                        && t.hash_type == json::ScriptHashType::Type
                        && t.args.as_bytes() == cwbtc_args().as_ref() =>
                    {
                        // Skip malformed / non-16B token cells rather than
                        // aborting the whole batch.
                        if live.output_data.len() == 16 {
                            token_cells.push(live);
                        }
                    }
                    None if live.output_data.is_empty() => plain_cells.push(live),
                    _ => {}
                }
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
        if token_cells.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        // Node-side liveness + lock/data verification before the SDK builder
        // may touch any candidate. Transport/RPC failures abort early after a
        // few consecutive errors instead of timing out once per candidate.
        let mut verified_tokens = Vec::new();
        let mut verified_plain = Vec::new();
        let mut consecutive_rpc_errors = 0u32;
        let mut total_rpc_errors = 0u32;
        for (is_token, list) in [(true, token_cells.as_slice()), (false, plain_cells.as_slice())] {
            for c in list {
                match verify_candidate(&self.client, &self.lock, c, is_token) {
                    Ok(valid) => {
                        // Successful get_live_cell RPC round-trip (whether the
                        // cell is valid or dead) breaks any RPC-error streak.
                        consecutive_rpc_errors = 0;
                        if valid {
                            if is_token {
                                verified_tokens.push(c.clone());
                            } else {
                                verified_plain.push(c.clone());
                            }
                        }
                    }
                    Err(e) => {
                        consecutive_rpc_errors += 1;
                        total_rpc_errors += 1;
                        if consecutive_rpc_errors >= MAX_CONSECUTIVE_LIVENESS_RPC_ERRORS {
                            return Err(PudgeError::NodeUnavailable(format!(
                                "{consecutive_rpc_errors} consecutive get_live_cell RPC failures \
                                 in cWBTC candidate scan (last: {e}); aborting early"
                            )));
                        }
                    }
                }
            }
        }
        // Only surface node-outage when RPC errors actually occurred; when
        // all candidate token cells are simply spent/dead (stale indexer)
        // with zero RPC errors, fall through to prefix selection which
        // returns 0 -> Ok(None) so claims stay queued normally.
        if total_rpc_errors > 0
            && ((!token_cells.is_empty() && verified_tokens.is_empty())
                || (token_cells.len() + plain_cells.len() > 0
                    && verified_tokens.is_empty()
                    && verified_plain.is_empty()))
        {
            return Err(PudgeError::NodeUnavailable(
                "all candidate cWBTC wallet cells failed node liveness verification".into(),
            ));
        }
        Ok((verified_tokens, verified_plain))
    }

    fn build_tx_blocking(
        &self,
        claims: &[ClaimRow],
        occupied: &HashSet<String>,
    ) -> Result<Option<BuiltTx>, PudgeError> {
        let (tokens, plain) = self.live_candidates(occupied)?;
        let prefix = select_cwbtc_prefix(claims, &tokens, &plain);
        if prefix == 0 {
            return Ok(None);
        }
        build_signed_cwbtc_tx(
            &self.lock,
            &self.key,
            Some(&self.client),
            tokens,
            plain,
            &claims[..prefix],
            self.max_fee_shannons,
        )
    }
}

/// Largest prefix of `claims` fundable by the verified unoccupied token +
/// plain CKB cells. Prevents a surplus of queued claims (or a head claim
/// whose token sum exceeds the wallet) from stalling payable claims behind
/// it; returns 0 when even the first claim cannot be funded.
pub fn select_cwbtc_prefix(claims: &[ClaimRow], tokens: &[LiveCell], plain: &[LiveCell]) -> usize {
    let total_plain_cap: u64 = plain
        .iter()
        .map(|c| {
            let v: u64 = c.output.capacity().unpack();
            v
        })
        .sum();
    let mut sorted_tokens: Vec<(u128, u64)> = tokens
        .iter()
        .map(|c| {
            let cap: u64 = c.output.capacity().unpack();
            (token_amount(c.output_data.as_ref()).unwrap_or(0), cap)
        })
        .collect();
    sorted_tokens.sort_by_key(|(amt, _)| *amt);

    let mut acc_token = 0u128;
    let mut acc_token_cap = 0u64;
    let mut ti = 0;
    let mut best = 0;
    let mut needed_token = 0u128;
    for (i, claim) in claims.iter().enumerate() {
        if claim.amount_base != CWBTC_CLAIM_BASE {
            break;
        }
        needed_token += claim.amount_base as u128;
        while acc_token < needed_token && ti < sorted_tokens.len() {
            acc_token += sorted_tokens[ti].0;
            acc_token_cap += sorted_tokens[ti].1;
            ti += 1;
        }
        if acc_token < needed_token {
            break;
        }
        // Recipients (i+1)*200 CKB + 146 CKB token change + 61 CKB plain
        // change + 2,000 shannons conservative fee allowance.
        let needed_cap = ((i + 1) as u64) * RECIPIENT_CAPACITY_SHANNONS
            + 146 * CKB_SHANNONS
            + MIN_OCCUPIED_CAPACITY
            + 2_000;
        if acc_token_cap + total_plain_cap >= needed_cap {
            best = i + 1;
        } else {
            break;
        }
    }
    best
}

fn verify_candidate(
    client: &CkbRpcClient,
    lock: &Script,
    cell: &LiveCell,
    is_token: bool,
) -> Result<bool, String> {
    let status = client
        .get_live_cell(
            json::OutPoint {
                tx_hash: cell.out_point.tx_hash().unpack(),
                index: {
                    let idx: u32 = cell.out_point.index().unpack();
                    idx.into()
                },
            },
            true,
        )
        .map_err(|e| format!("get_live_cell failed: {e}"))?;
    if status.status != "live" {
        return Ok(false);
    }
    let Some(info) = status.cell else { return Ok(false) };
    let output = CellOutput::from(info.output);
    let data = info
        .data
        .map(|d| d.content.into_bytes())
        .unwrap_or_default();
    if output.lock() != *lock || output.capacity() != cell.output.capacity() {
        return Ok(false);
    }
    Ok(if is_token {
        output.type_().to_opt().as_ref() == Some(&cwbtc_type_script())
            && token_amount(data.as_ref()).is_ok()
            && data.as_ref() == cell.output_data.as_ref()
    } else {
        output.type_().is_none() && data.is_empty()
    })
}

// ---------------------------------------------------------------------------
// Engines: dedicated cWBTC engine + dual-asset real Pudge facade
// ---------------------------------------------------------------------------

/// Real Pudge cWBTC engine (cWBTC asset only).
pub struct PudgeCwbtcEngine {
    inner: Arc<PudgeCwbtcInner>,
}

impl PudgeCwbtcEngine {
    pub fn connect(cfg: &PudgeConfig, secrets_path: &Path) -> Result<Self, PudgeError> {
        Ok(Self {
            inner: Arc::new(PudgeCwbtcInner::connect(cfg, secrets_path)?),
        })
    }

    pub fn wallet_address(&self) -> String {
        lock_to_address(&self.inner.lock)
    }
}

impl fmt::Debug for PudgeCwbtcEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PudgeCwbtcEngine")
            .field("rpc", &self.inner.rpc)
            .field("indexer", &self.inner.indexer)
            .finish_non_exhaustive()
    }
}

impl TxEngine for PudgeCwbtcEngine {
    fn supports(&self, asset: Asset) -> bool {
        asset == Asset::Cwbtc
    }

    fn build_tx<'a>(
        &'a self,
        state: &'a FaucetState,
        claims: &'a [ClaimRow],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<BuiltTx>, EngineError>> + Send + 'a>,
    > {
        let inner = self.inner.clone();
        Box::pin(async move {
            let occupied = occupied_outpoints(state).await;
            let claims = claims.to_vec();
            tokio::task::spawn_blocking(move || inner.build_tx_blocking(&claims, &occupied))
                .await
                .map_err(|e| EngineError::Message(format!("pudge cWBTC build task failed: {e}")))?
                .map_err(|e| EngineError::Message(e.to_string()))
        })
    }
}

/// Real Pudge engine facade: native CKB via `PudgeEngine`, plus optional
/// real cWBTC via `PudgeCwbtcEngine` when a separate key file is configured.
/// Both assets share the same `Sender` state machine and `PudgeNode`.
#[derive(Debug)]
pub struct PudgeRealEngine {
    ckb: PudgeEngine,
    cwbtc: Option<PudgeCwbtcEngine>,
}

impl PudgeRealEngine {
    pub fn connect(
        ckb_cfg: &PudgeConfig,
        cwbtc_cfg: Option<&PudgeConfig>,
    ) -> Result<Self, PudgeError> {
        Self::connect_with_cell_dep_cache(ckb_cfg, cwbtc_cfg, None)
    }

    /// Like `connect`, optionally caching the resolved CKB sighash cell dep
    /// on local disk so warm restarts skip the genesis block download.
    pub fn connect_with_cell_dep_cache(
        ckb_cfg: &PudgeConfig,
        cwbtc_cfg: Option<&PudgeConfig>,
        cache_path: Option<&Path>,
    ) -> Result<Self, PudgeError> {
        let ckb = PudgeEngine::connect_with_cell_dep_cache(ckb_cfg, cache_path)?;
        let cwbtc = match cwbtc_cfg {
            Some(cw_cfg) => {
                let engine = PudgeCwbtcEngine::connect(cw_cfg, &cw_cfg.secrets_path)?;
                if engine.wallet_address() == ckb.wallet_address() {
                    return Err(PudgeError::InvalidSecrets(
                        "cWBTC hot wallet must be a dedicated Pudge wallet different from the native CKB hot wallet".into(),
                    ));
                }
                Some(engine)
            }
            None => None,
        };
        Ok(Self { ckb, cwbtc })
    }

    pub fn ckb_wallet_address(&self) -> String {
        self.ckb.wallet_address()
    }

    pub fn cwbtc_wallet_address(&self) -> Option<String> {
        self.cwbtc.as_ref().map(PudgeCwbtcEngine::wallet_address)
    }

    pub fn rpc_url(&self) -> String {
        self.ckb.inner_rpc()
    }
}

impl TxEngine for PudgeRealEngine {
    fn supports(&self, asset: Asset) -> bool {
        match asset {
            Asset::Ckb => true,
            Asset::Cwbtc => self.cwbtc.is_some(),
        }
    }

    fn build_tx<'a>(
        &'a self,
        state: &'a FaucetState,
        claims: &'a [ClaimRow],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<BuiltTx>, EngineError>> + Send + 'a>,
    > {
        match claims.first().and_then(|c| Asset::parse(&c.asset).ok()) {
            Some(Asset::Ckb) => self.ckb.build_tx(state, claims),
            Some(Asset::Cwbtc) => match &self.cwbtc {
                Some(engine) => engine.build_tx(state, claims),
                None => Box::pin(async {
                    Err(EngineError::Message(
                        "real cWBTC is not configured on this instance".into(),
                    ))
                }),
            },
            None => Box::pin(async { Ok(None) }),
        }
    }
}

/// Derive the Pudge testnet address of a public lock script (test/helper).
pub fn pudge_address_of_lock(lock: &Script) -> String {
    SdkAddress::new(
        NetworkType::Testnet,
        AddressPayload::from(lock.clone()),
        false,
    )
    .to_string()
}

/// Signer recovery helper exposed for offline signature verification.
#[allow(deprecated)] // from_digest API churn; mirrors pudge.rs signing tests
pub fn verify_hot_wallet_signature(
    tx: &TransactionView,
    expected_lock: &Script,
) -> Result<bool, PudgeError> {
    if tx.witnesses().is_empty() {
        return Ok(false);
    }
    let witness_args = ckb_types::packed::WitnessArgs::from_slice(&tx.witnesses().get(0).unwrap().raw_data())
        .map_err(|e| PudgeError::Internal(format!("witness parse: {e}")))?;
    let Some(lock_bytes) = witness_args.lock().to_opt() else {
        return Ok(false);
    };
    if lock_bytes.raw_data().len() != 65 {
        return Ok(false);
    }
    let msg = crate::pudge::sighash_message(tx);
    let raw = lock_bytes.raw_data();
    let recovery_id = secp256k1::ecdsa::RecoveryId::try_from(raw[64] as i32)
        .map_err(|e| PudgeError::Internal(format!("recovery id: {e}")))?;
    let sig = secp256k1::ecdsa::RecoverableSignature::from_compact(&raw[..64], recovery_id)
        .map_err(|e| PudgeError::Internal(format!("signature parse: {e}")))?;
    let message = secp256k1::Message::from_slice(&msg)
        .map_err(|e| PudgeError::Internal(format!("message: {e}")))?;
    let pubkey = ckb_sdk::SECP256K1
        .recover_ecdsa(&message, &sig)
        .map_err(|e| PudgeError::Internal(format!("recover: {e}")))?;
    let hash160 = ckb_hash::blake2b_256(&pubkey.serialize()[..]);
    Ok(expected_lock.args().raw_data() == hash160[..20])
}
