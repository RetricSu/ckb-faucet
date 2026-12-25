//! Real Pudge (CKB testnet) native CKB sender adapter (task 接入原生 CKB
//! 真实发放; docs/architecture.md §5–§7 stage 1). Explicit opt-in mode: the
//! service stays on the local mock unless real mode is configured with a
//! Pudge RPC endpoint, a restricted (0600, gitignored) local key file and a
//! dedicated SQLite database claimed by the mode guard (lib.rs
//! `claim_sender_mode`).
//!
//! Safety boundaries:
//!   * Pudge gating — before construction and again before every broadcast,
//!     the node must report `chain = ckb_testnet` AND a genesis block hash
//!     equal to the pinned `PUDGE_GENESIS_HASH`.
//!   * Input selection — every spent input is a confirmed (at least
//!     `min_confirmations` deep), type-less, data-less, live cell whose lock
//!     is exactly this hot wallet's sighash lock, cross-checked against the
//!     node (`get_live_cell`) and the indexer's confirmed tip, and never
//!     already present in `input_occupancies`.
//!   * Persistence before broadcast — the sender state machine persists the
//!     full signed transaction, its hash, membership and every input
//!     occupancy before any `send_transaction`; recovery replays the same
//!     bytes by the same hash (sender.rs).
//!   * CKB only — `supports()` admits `Asset::Ckb` alone; no cWBTC claim can
//!     be batched, broadcast or shown as on-chain in this mode.
//!   * Secrets — the private key is read once from the local file, kept in
//!     memory only, and never appears in logs, errors, evidence or review
//!     material. All error messages are redaction-safe by construction.
//!
//! Signing reuses the logic verified in docs/pudge-native-ckb-batch-
//! verification.md: RFC 0026 sighash-all (same message construction as
//! ckb-sdk's `unlock::generate_message` for a single input group — the first
//! input's placeholder WitnessArgs is hashed and other group witnesses are
//! empty), the node weight fee formula `max(size, cycles × 0.0001705714)`
//! at 1000 shannons/KW plus a 1000-shannon margin, and the invariant
//! `fee == inputs − outputs − change`.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use ckb_hash::new_blake2b;
use ckb_jsonrpc_types as json;
use ckb_sdk::{
    constants::SIGHASH_TYPE_HASH,
    rpc::{
        ckb_indexer::{Order, ScriptType, SearchKey, SearchMode},
        CkbRpcClient, IndexerRpcClient,
    },
    Address as SdkAddress, AddressPayload, NetworkType, SECP256K1,
};
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, DepType, ScriptHashType, TransactionBuilder, TransactionView},
    packed::{self, CellDep, CellInput, CellOutput, OutPoint, Script, WitnessArgs},
    prelude::*,
    H160, H256,
};
use secp256k1::{Message, SecretKey};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::address::parse_pudge_address;
use crate::engine::{BuiltTx, EngineError, OccupiedInput, TxEngine};
use crate::sender::{MockNode, RpcOutcome};
use crate::{Asset, ClaimRow, FaucetState};

/// 1 CKB = 10^8 shannons.
pub const CKB_SHANNONS: u64 = 100_000_000;
/// secp256k1_blake160 lock output minimum occupied capacity (8+32+1+20 bytes).
pub const MIN_OCCUPIED_CAPACITY: u64 = 61 * CKB_SHANNONS;
/// Testnet default fee rate: 1000 shannons / KB (weight).
pub const FEE_RATE_PER_KB: u64 = 1000;
/// Margin over the node-billed weight fee (node-verified cycles can exceed
/// `estimate_cycles` slightly; see the batch verification report).
pub const FEE_MARGIN_SHANNONS: u64 = 1000;

/// Pudge testnet chain name (`get_blockchain_info.chain`).
pub const PUDGE_CHAIN_NAME: &str = "ckb_testnet";
/// Pudge genesis block hash — the trusted genesis identity. Verified against
/// `https://testnet.ckb.dev` (get_block_hash 0) on 2026-12-09.
pub const PUDGE_GENESIS_HASH: &str =
    "0x10639e0895502b5688a6be8cf69460d76541bfa4821629d86d62ba0aae3f9606";
/// Pudge secp256k1_blake160_sighash_all dep-group transaction hash (genesis
/// `SIGHASH_GROUP_OUTPUT_LOC`); fixed by `PUDGE_GENESIS_HASH`.
pub const SIGHASH_DEP_TX: &str =
    "0xf8de3bb47d055cdf460d93a2a6e1b05f7432f9777c8c474abf4eec1d4aee5d37";
pub const SIGHASH_DEP_INDEX: u32 = 0;

/// TCP connect timeout for all node/indexer HTTP clients.
pub const RPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Total per-call timeout for routine node/indexer RPC calls (bounds any
/// half-open connection so a stalled node cannot hang a worker forever).
pub const RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Abort candidate liveness scans after this many consecutive transport/RPC
/// failures so an unreachable node fails fast instead of timing out per cell.
pub(crate) const MAX_CONSECUTIVE_LIVENESS_RPC_ERRORS: u32 = 3;

// ---------------------------------------------------------------------------
// Configuration and errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PudgeConfig {
    pub rpc: String,
    pub indexer: String,
    /// Local key file (JSON, 0600, gitignored). Required.
    pub secrets_path: PathBuf,
    /// Hard cap on the node-billed fee per batch; a computed fee above this
    /// refuses to construct (protects against fee-formula surprises).
    pub max_fee_shannons: u64,
    /// Required confirmations before a live cell may be selected as input.
    pub min_confirmations: u64,
}

impl Default for PudgeConfig {
    fn default() -> Self {
        Self {
            rpc: "https://testnet.ckb.dev".to_string(),
            indexer: "https://testnet.ckb.dev/indexer".to_string(),
            secrets_path: PathBuf::from(".secrets/faucet-pudge.json"),
            max_fee_shannons: CKB_SHANNONS / 100, // 0.01 CKB
            min_confirmations: 4,
        }
    }
}

/// Redaction-safe by construction: no variant ever carries key material,
/// secret file contents or full request payloads.
#[derive(Debug)]
pub enum PudgeError {
    NetworkMismatch { reported: String },
    GenesisMismatch { reported: String },
    NodeUnavailable(String),
    InvalidSecrets(String),
    InvalidRecipient(String),
    InsufficientFunds(String),
    FeeTooHigh { fee: u64, cap: u64 },
    Internal(String),
}

impl fmt::Display for PudgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PudgeError::NetworkMismatch { reported } => {
                write!(f, "node reports chain {reported:?}, expected {PUDGE_CHAIN_NAME:?}")
            }
            PudgeError::GenesisMismatch { reported } => {
                write!(f, "node genesis hash {reported} does not match pinned Pudge genesis")
            }
            PudgeError::NodeUnavailable(what) => write!(f, "node RPC unavailable: {what}"),
            PudgeError::InvalidSecrets(what) => write!(f, "invalid Pudge secrets file: {what}"),
            PudgeError::InvalidRecipient(what) => write!(f, "invalid recipient output: {what}"),
            PudgeError::InsufficientFunds(what) => write!(f, "insufficient live cells: {what}"),
            PudgeError::FeeTooHigh { fee, cap } => {
                write!(f, "computed fee {fee} shannons exceeds cap {cap}")
            }
            PudgeError::Internal(what) => write!(f, "internal error: {what}"),
        }
    }
}

impl std::error::Error for PudgeError {}

// ---------------------------------------------------------------------------
// Secrets (local file injection only)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Serialize)]
pub struct PudgeSecretsFile {
    /// hex private key, optionally 0x-prefixed. Never logged or re-serialized.
    pub private_key: String,
    /// The hot wallet's Pudge address (legacy or CKB2021 encoding, or empty to
    /// derive); when non-empty its lock script must match the derived key.
    pub address: String,
}

pub struct PudgeSecrets {
    pub(crate) key: SecretKey,
    pub(crate) lock: Script,
    pub address: String,
}

impl PudgeSecrets {
    /// The hot wallet's public lock script (never key material).
    pub fn lock_script(&self) -> &Script {
        &self.lock
    }

    /// Sign a transaction whose inputs all belong to this wallet.
    pub fn sign(&self, tx: TransactionView) -> Result<TransactionView, PudgeError> {
        sign_tx(tx, &self.key)
    }
}

// Never includes the key: secrets must stay out of logs, errors and reviews.
impl fmt::Debug for PudgeSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PudgeSecrets")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

/// Load and validate the key file: exists, is a regular file, has no
/// group/other permission bits (0600 or stricter), parses, and its address
/// matches the key-derived lock. The key itself never reaches any error or
/// log output.
pub fn load_secrets(path: &Path) -> Result<PudgeSecrets, PudgeError> {
    let meta = fs::metadata(path).map_err(|e| {
        PudgeError::InvalidSecrets(format!("cannot read {}: {e}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(PudgeError::InvalidSecrets(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(PudgeError::InvalidSecrets(format!(
                "{} must not be readable by group/other (chmod 600)",
                path.display()
            )));
        }
    }
    let text = fs::read_to_string(path)
        .map_err(|e| PudgeError::InvalidSecrets(format!("cannot read {}: {e}", path.display())))?;
    let file: PudgeSecretsFile = serde_json::from_str(&text).map_err(|e| {
        PudgeError::InvalidSecrets(format!("{} is not valid JSON: {e}", path.display()))
    })?;
    let key_bytes = hex_decode(file.private_key.trim_start_matches("0x")).ok_or_else(|| {
        PudgeError::InvalidSecrets("private_key is not valid hex".to_string())
    })?;
    let key = SecretKey::from_slice(&key_bytes).map_err(|_| {
        PudgeError::InvalidSecrets("private_key is not a valid secp256k1 key".to_string())
    })?;
    let lock = key_to_lock(&key);
    let address = lock_to_address(&lock);
    let given = file.address.trim();
    if !given.is_empty() {
        // Compare the lock script once so both the legacy short address and
        // the CKB2021 bech32m address of this key are accepted.
        let given_lock = parse_pudge_address(given).map_err(|e| {
            PudgeError::InvalidSecrets(format!("secrets address is invalid: {e}"))
        })?;
        let hash_type = ScriptHashType::try_from(given_lock.hash_type).map_err(|_| {
            PudgeError::InvalidSecrets("secrets address has invalid hash_type".to_string())
        })?;
        let code_hash = <[u8; 32]>::try_from(&given_lock.code_hash[..]).map_err(|_| {
            PudgeError::InvalidSecrets("secrets address has invalid code_hash".to_string())
        })?;
        let given_script = Script::new_builder()
            .code_hash(code_hash.pack())
            .hash_type(hash_type)
            .args(Bytes::from(given_lock.args).pack())
            .build();
        if given_script != lock {
            return Err(PudgeError::InvalidSecrets(
                "address does not match the derived key".to_string(),
            ));
        }
    }
    Ok(PudgeSecrets {
        key,
        lock,
        address,
    })
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    s.as_bytes()
        .chunks(2)
        .map(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok())
        .collect()
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

// ---------------------------------------------------------------------------
// Keys, locks, fee math, signing (verified logic, see module docs)
// ---------------------------------------------------------------------------

pub(crate) fn key_to_lock(key: &SecretKey) -> Script {
    let pubkey = secp256k1::PublicKey::from_secret_key(&SECP256K1, key);
    let hash160 = H160::from_slice(&ckb_hash::blake2b_256(&pubkey.serialize()[..])[..20])
        .expect("blake160");
    lock_from_pubkey_hash(&hash160)
}

fn lock_from_pubkey_hash(hash160: &H160) -> Script {
    Script::new_builder()
        .code_hash(SIGHASH_TYPE_HASH.pack())
        .hash_type(ScriptHashType::Type)
        .args(Bytes::from(hash160.as_bytes().to_vec()).pack())
        .build()
}

/// Pinned Pudge sighash dep group (`0xf8de…5d37#0`, `dep_type = dep_group`),
/// like `cwbtc_cell_dep()` in `pudge_cwbtc.rs`. It is fixed by the genesis block
/// whose hash is pinned in `PUDGE_GENESIS_HASH` (checked live by `verify_network`
/// at connect and before every broadcast), so startup never downloads the
/// ~2.3 MB genesis block or writes a cell-dep cache file.
pub fn sighash_cell_dep() -> CellDep {
    CellDep::new_builder()
        .out_point(
            OutPoint::new_builder()
                .tx_hash(
                    H256::from_str(SIGHASH_DEP_TX.trim_start_matches("0x"))
                        .expect("valid sighash dep tx hash")
                        .pack(),
                )
                .index(SIGHASH_DEP_INDEX)
                .build(),
        )
        .dep_type(DepType::DepGroup)
        .build()
}

/// Encode a lock script as a CKB2021 (bech32m) Pudge testnet address.
/// Only the string encoding changes; the lock script and on-chain identity
/// are identical to the deprecated legacy short address.
pub fn lock_to_address(lock: &Script) -> String {
    SdkAddress::new(
        NetworkType::Testnet,
        AddressPayload::from(lock.clone()),
        true,
    )
    .to_string()
}

/// Legacy Bech32 encoding (`is_new = false`) used ONLY for stable `faucet-ops`
/// pending-ledger and flock filenames, so on-disk ledgers and locks written by
/// pre-CKB2021 versions remain authoritative across upgrades. Not for display.
pub fn legacy_ledger_address_of_lock(lock: &Script) -> String {
    SdkAddress::new(
        NetworkType::Testnet,
        AddressPayload::from(lock.clone()),
        false,
    )
    .to_string()
}

/// Node billing weight: `max(serialized bytes, cycles × 0.0001705714)`
/// (ckb-types `get_transaction_weight`).
pub fn tx_weight(size: usize, cycles: u64) -> u64 {
    const DEFAULT_BYTES_PER_CYCLES: f64 = 0.000_170_571_4_f64;
    std::cmp::max(size as u64, (cycles as f64 * DEFAULT_BYTES_PER_CYCLES) as u64)
}

/// Fee for a weight at the testnet rate of 1000 shannons/KW = 1 shannon
/// per weight byte, so the fee equals the weight (whole-KW rounding is a
/// no-op at this rate).
pub fn fee_for_weight(weight: u64) -> u64 {
    (weight * FEE_RATE_PER_KB).div_ceil(1000) * 1000 / FEE_RATE_PER_KB
}

fn provisional_fee() -> u64 {
    // Lower-bound size estimate for a small single-input tx; the two-phase
    // build replaces it with the measured weight fee before signing final.
    600 * FEE_RATE_PER_KB / 1000
}

/// Sign every input (one sighash input group owned entirely by the hot
/// wallet) per RFC 0026 sighash-all, mirroring ckb-sdk's
/// `unlock::generate_message`: the message hashes the first input's
/// WitnessArgs placeholder (65-zero lock) with all other group witnesses
/// empty; the recovered signature goes into the first input's witness and
/// the other group witnesses stay empty.
#[allow(deprecated)] // from_digest API churn; the verify tool signs the same way
fn sign_tx(tx: TransactionView, key: &SecretKey) -> Result<TransactionView, PudgeError> {
    let input_count = tx.inputs().len();
    if input_count == 0 {
        return Err(PudgeError::Internal("cannot sign a tx with no inputs".into()));
    }
    let message = Message::from_slice(&sighash_message(&tx))
        .map_err(|e| PudgeError::Internal(format!("sign message: {e}")))?;
    let sig = SECP256K1.sign_ecdsa_recoverable(&message, key);
    let (recid, sig_bytes) = sig.serialize_compact();
    let mut lock_bytes = [0u8; 65];
    lock_bytes[..64].copy_from_slice(&sig_bytes);
    lock_bytes[64] = i32::from(recid) as u8;
    let signed_witness = WitnessArgs::new_builder()
        .lock(Some(Bytes::from(lock_bytes.to_vec())).pack())
        .build();
    let mut witnesses: Vec<packed::Bytes> = vec![signed_witness.as_bytes().pack()];
    witnesses.extend(std::iter::repeat_n(Bytes::new().pack(), input_count - 1));
    Ok(tx
        .as_advanced_builder()
        .set_witnesses(witnesses)
        .build())
}

/// Recompute the RFC 0026 sighash-all message for `tx` (test/review hook):
/// same construction as `sign_tx` with the zero-lock placeholder.
pub fn sighash_message(tx: &TransactionView) -> [u8; 32] {
    let placeholder = WitnessArgs::new_builder()
        .lock(Some(Bytes::from(vec![0u8; 65])).pack())
        .build();
    let mut blake2b = new_blake2b();
    blake2b.update(tx.hash().as_slice());
    blake2b.update(&(placeholder.as_bytes().len() as u64).to_le_bytes());
    blake2b.update(&placeholder.as_bytes());
    for _ in 1..tx.inputs().len() {
        blake2b.update(&0u64.to_le_bytes());
    }
    let mut msg = [0u8; 32];
    blake2b.finalize(&mut msg);
    msg
}

/// Validate queued CKB claims into recipient outputs: exact capacity, lock
/// script reconstructable, and capacity >= the output's occupied capacity.
/// Shared by construction and tests.
pub fn recipient_outputs(claims: &[ClaimRow]) -> Result<Vec<CellOutput>, PudgeError> {
    let mut outs = Vec::with_capacity(claims.len());
    for c in claims {
        if c.asset != "ckb" {
            return Err(PudgeError::InvalidRecipient(format!(
                "claim {} is asset {:?}, real mode sends CKB only",
                c.id, c.asset
            )));
        }
        let hash_type = ScriptHashType::try_from(c.lock_hash_type as u8).map_err(|_| {
            PudgeError::InvalidRecipient(format!("claim {} has invalid lock hash_type", c.id))
        })?;
        let code_hash = <[u8; 32]>::try_from(&c.lock_code_hash[..]).map_err(|_| {
            PudgeError::InvalidRecipient(format!("claim {} has invalid lock code_hash", c.id))
        })?;
        let lock = Script::new_builder()
            .code_hash(code_hash.pack())
            .hash_type(hash_type)
            .args(Bytes::from(c.lock_args.clone()).pack())
            .build();
        // CKB claims store amount_base in CKB units (10_000 / 100_000 /
        // 300_000); the chain works in shannons.
        let capacity = Capacity::shannons(c.amount_base as u64 * CKB_SHANNONS);
        let output = CellOutput::new_builder()
            .lock(lock)
            .capacity(capacity.pack())
            .build();
        let occupied = output
            .occupied_capacity(Capacity::bytes(0).expect("zero capacity"))
            .map_err(|e| {
                PudgeError::InvalidRecipient(format!("claim {} occupied capacity: {e}", c.id))
            })?;
        if capacity < occupied {
            return Err(PudgeError::InvalidRecipient(format!(
                "claim {} amount {} below occupied capacity {}",
                c.id,
                c.amount_base,
                occupied.as_u64()
            )));
        }
        outs.push(output);
    }
    Ok(outs)
}

// ---------------------------------------------------------------------------
// Node connection, Pudge gating, live-cell selection, tx construction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct LiveCell {
    outpoint: OutPoint,
    capacity: u64,
}

struct PudgeInner {
    rpc: String,
    indexer: String,
    client: CkbRpcClient,
    indexer_client: IndexerRpcClient,
    key: SecretKey,
    lock: Script,
    cell_dep: CellDep,
    max_fee_shannons: u64,
    min_confirmations: u64,
}

/// Build a pooled HTTP RPC client with explicit connect and total timeouts.
pub(crate) fn new_rpc_client(url: &str, timeout: Duration) -> Result<CkbRpcClient, PudgeError> {
    CkbRpcClient::with_builder(url, |b| b.connect_timeout(RPC_CONNECT_TIMEOUT).timeout(timeout))
        .map_err(|e| PudgeError::NodeUnavailable(format!("build RPC client for {url}: {e}")))
}

/// Build a pooled HTTP indexer client with explicit connect and total timeouts.
pub(crate) fn new_indexer_client(
    url: &str,
    timeout: Duration,
) -> Result<IndexerRpcClient, PudgeError> {
    IndexerRpcClient::with_builder(url, |b| b.connect_timeout(RPC_CONNECT_TIMEOUT).timeout(timeout))
        .map_err(|e| PudgeError::NodeUnavailable(format!("build indexer client for {url}: {e}")))
}

impl PudgeInner {
    /// Connect and gate: the RPC must be Pudge by network name AND trusted
    /// genesis hash; the sighash cell dep is the pinned constant fixed by
    /// that genesis.
    fn connect(cfg: &PudgeConfig) -> Result<Self, PudgeError> {
        let client = new_rpc_client(&cfg.rpc, RPC_TIMEOUT)?;
        verify_network(&client)?;
        let indexer_client = new_indexer_client(&cfg.indexer, RPC_TIMEOUT)?;
        let secrets = load_secrets(&cfg.secrets_path)?;
        Ok(Self {
            rpc: cfg.rpc.clone(),
            indexer: cfg.indexer.clone(),
            client,
            indexer_client,
            key: secrets.key,
            lock: secrets.lock,
            cell_dep: sighash_cell_dep(),
            max_fee_shannons: cfg.max_fee_shannons,
            min_confirmations: cfg.min_confirmations,
        })
    }

    /// Confirmed, unoccupied, native-CKB live cells of this wallet, smallest
    /// first. `occupied` is the set of outpoint ids already recorded in
    /// `input_occupancies`.
    fn live_cells(&self, occupied: &std::collections::HashSet<String>) -> Result<Vec<LiveCell>, PudgeError> {
        let indexer = &self.indexer_client;
        let tip = indexer
            .get_indexer_tip()
            .map_err(|e| PudgeError::NodeUnavailable(format!("get_indexer_tip failed: {e}")))?
            .ok_or_else(|| PudgeError::NodeUnavailable("indexer tip unavailable".into()))?;
        let tip_number: u64 = tip.block_number.into();
        let mut cells = Vec::new();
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
                // Native CKB only: no type script and empty data.
                if cell.output.type_.is_some() {
                    continue;
                }
                if let Some(data) = &cell.output_data {
                    if !data.as_bytes().is_empty() {
                        continue;
                    }
                }
                let capacity: u64 = cell.output.capacity.into();
                let block_number: u64 = cell.block_number.into();
                // The indexer only returns committed cells; still require the
                // configured confirmation depth.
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
                cells.push(LiveCell {
                    outpoint,
                    capacity,
                });
            }
            if page.objects.is_empty() || page.last_cursor.as_bytes().is_empty() {
                break;
            }
            let cursor = page.last_cursor;
            if after.as_ref() == Some(&cursor) {
                break; // cursor no longer advances: defensive stop
            }
            after = Some(cursor);
        }
        cells.sort_by_key(|c| c.capacity);
        Ok(cells)
    }

    /// Node-side liveness + lock re-check for one candidate input: it must be
    /// a confirmed live cell owned exactly by this wallet.
    fn verify_input_live(&self, cell: &LiveCell) -> Result<(), PudgeError> {
        let status = self
            .client
            .get_live_cell(json::OutPoint::from(cell.outpoint.clone()), false)
            .map_err(|e| PudgeError::NodeUnavailable(format!("get_live_cell failed: {e}")))?;
        if status.status == "live" {
            let info = status.cell.ok_or_else(|| {
                PudgeError::InsufficientFunds("live cell response missing cell info".into())
            })?;
            let output = CellOutput::from(info.output);
            if output.lock() != self.lock || output.type_().is_some() {
                return Err(PudgeError::InsufficientFunds(
                    "candidate input lock/type mismatch with the hot wallet".into(),
                ));
            }
            Ok(())
        } else {
            Err(PudgeError::InsufficientFunds(format!(
                "candidate input {} is not a confirmed live cell (status {})",
                outpoint_id(&cell.outpoint),
                status.status
            )))
        }
    }

    /// Two-phase construction + signing (see module docs). Funds the longest
    /// fundable run of claims, skipping an unpayable head (a single whale
    /// claim must not stall the whole queue, and a stale candidate input
    /// must not abort the build); `None` if nothing can be funded now.
    fn build_tx_blocking(
        &self,
        claims: &[ClaimRow],
        occupied: &std::collections::HashSet<String>,
    ) -> Result<Option<BuiltTx>, PudgeError> {
        let outputs_needed = recipient_outputs(claims)?;
        let cells = self.live_cells(occupied)?;
        // Node-side liveness/lock re-check: drop candidates that fail instead
        // of aborting the whole build (review finding); a stale indexer
        // entry simply stops being a candidate.
        let mut verified = Vec::new();
        let mut consecutive_rpc_errors = 0u32;
        let mut total_rpc_errors = 0u32;
        for cell in &cells {
            match self.verify_input_live(cell) {
                Ok(()) => {
                    verified.push(cell.clone());
                    consecutive_rpc_errors = 0;
                }
                // get_live_cell RPC SUCCEEDED and reported a dead/non-wallet
                // cell: node is reachable, so this also breaks an RPC-error
                // streak and must not be counted as a failure.
                Err(PudgeError::InsufficientFunds(_)) => {
                    consecutive_rpc_errors = 0;
                }
                Err(e) => {
                    consecutive_rpc_errors += 1;
                    total_rpc_errors += 1;
                    if consecutive_rpc_errors >= MAX_CONSECUTIVE_LIVENESS_RPC_ERRORS {
                        return Err(PudgeError::NodeUnavailable(format!(
                            "{consecutive_rpc_errors} consecutive get_live_cell RPC failures \
                             (last: {e}); aborting candidate scan early"
                        )));
                    }
                }
            }
        }
        // Only treat an empty verified set as a node outage when RPC errors
        // actually occurred; if every candidate is simply dead/spent on chain
        // (stale indexer), proceed to normal selection which returns Ok(None)
        // so claims stay queued instead of logging spurious node-outage errors.
        if !cells.is_empty() && verified.is_empty() && total_rpc_errors > 0 {
            return Err(PudgeError::NodeUnavailable(format!(
                "all {} candidate inputs failed node liveness verification ({} RPC errors)",
                cells.len(), total_rpc_errors
            )));
        }

        let out_totals: Vec<u64> = outputs_needed
            .iter()
            .map(|o| {
                let c: u64 = o.capacity().unpack();
                c
            })
            .collect();
        let cell_caps: Vec<u64> = verified.iter().map(|c| c.capacity).collect();
        let Some((s, k, used)) = select_fundable_run(
            &out_totals,
            &cell_caps,
            provisional_fee(),
            MIN_OCCUPIED_CAPACITY,
        ) else {
            return Ok(None);
        };
        let picked: Vec<LiveCell> = verified[..used].to_vec();
        let input_total: u64 = cell_caps[..used].iter().sum();
        let claims = &claims[s..k];
        let outputs = &outputs_needed[s..k];

        // (Inputs were node-verified before selection.)

        let assemble = |fee: u64| -> Result<(TransactionView, Vec<CellOutput>), PudgeError> {
            let out_total: u64 = outputs
                .iter()
                .map(|o| {
                    let c: u64 = o.capacity().unpack();
                    c
                })
                .sum();
            let change = input_total
                .checked_sub(out_total + fee)
                .ok_or_else(|| PudgeError::InsufficientFunds("inputs cannot cover outputs + fee".into()))?;
            if change < MIN_OCCUPIED_CAPACITY {
                return Err(PudgeError::InsufficientFunds(format!(
                    "change {change} below occupied capacity {MIN_OCCUPIED_CAPACITY}"
                )));
            }
            let change_output = CellOutput::new_builder()
                .lock(self.lock.clone())
                .capacity(Capacity::shannons(change).pack())
                .build();
            let mut all_outputs = outputs.to_vec();
            all_outputs.push(change_output);
            let mut builder = TransactionBuilder::default().cell_dep(self.cell_dep.clone());
            for cell in &picked {
                builder = builder.input(
                    CellInput::new_builder()
                        .previous_output(cell.outpoint.clone())
                        .build(),
                );
            }
            for output in &all_outputs {
                builder = builder.output(output.clone());
                builder = builder.output_data(Bytes::new());
            }
            Ok((builder.build(), all_outputs))
        };

        // Phase 1: provisional fee -> sign -> measure cycles.
        let (tx_v1, _) = assemble(provisional_fee())?;
        let tx_v1 = sign_tx(tx_v1, &self.key)?;
        let cycles = estimate_cycles(&self.client, &tx_v1)?;
        let final_fee = fee_for_weight(tx_weight(tx_v1.data().as_bytes().len(), cycles))
            + FEE_MARGIN_SHANNONS;
        if final_fee > self.max_fee_shannons {
            return Err(PudgeError::FeeTooHigh {
                fee: final_fee,
                cap: self.max_fee_shannons,
            });
        }

        // Phase 2: exact fee -> rebuild -> re-sign. Capacity fields are
        // fixed-width, so the serialized size does not change with the fee.
        let (tx_final, all_outputs) = assemble(final_fee)?;
        let tx_final = sign_tx(tx_final, &self.key)?;

        // Invariant: fee == inputs - outputs - change.
        let out_total: u64 = all_outputs
            .iter()
            .map(|o| {
                let c: u64 = o.capacity().unpack();
                c
            })
            .sum();
        if input_total - out_total != final_fee {
            return Err(PudgeError::Internal(format!(
                "fee invariant broken: inputs {input_total} - outputs {out_total} != fee {final_fee}"
            )));
        }
        let tx_hash = format!("0x{}", hex_encode(&tx_final.hash().as_bytes()));
        Ok(Some(BuiltTx {
            claim_ids: claims.iter().map(|c| c.id).collect(),
            tx_hash,
            tx_hex: tx_final.data().as_bytes().to_vec(),
            inputs: picked
                .iter()
                .map(|c| {
                    let mut hash = [0u8; 32];
                    hash.copy_from_slice(c.outpoint.tx_hash().as_slice());
                    let index: u32 = c.outpoint.index().unpack();
                    OccupiedInput {
                        tx_hash: hash.to_vec(),
                        output_index: index as i64,
                    }
                })
                .collect(),
        }))
    }
}

/// Pick the fundable run of claims: the oldest start whose longest fundable
/// prefix is covered by the smallest-first cell list (outputs + provisional
/// fee + change minimum). An unpayable head claim is SKIPPED so one whale
/// claim cannot stall the whole queue (review finding); `None` if nothing
/// is fundable. Returns `(start, end, used_cells)` with claims[start..end]
/// funded by cells[..used_cells]. Pure and offline-testable.
pub(crate) fn select_fundable_run(
    out_totals: &[u64],
    cells: &[u64],
    fee: u64,
    min_change: u64,
) -> Option<(usize, usize, usize)> {
    let n = out_totals.len();
    for s in 0..n {
        for k in (s + 1..=n).rev() {
            let need: u64 = out_totals[s..k].iter().sum::<u64>() + fee + min_change;
            let mut sum = 0u64;
            let mut used = 0usize;
            for cap in cells {
                sum += cap;
                used += 1;
                if sum >= need {
                    return Some((s, k, used));
                }
            }
        }
    }
    None
}

pub(crate) fn estimate_cycles(client: &CkbRpcClient, tx: &TransactionView) -> Result<u64, PudgeError> {
    let json_tx: json::Transaction = tx.data().into();
    let res = client
        .estimate_cycles(json_tx)
        .map_err(|e| PudgeError::NodeUnavailable(format!("estimate_cycles failed: {e}")))?;
    Ok(res.cycles.value())
}

pub fn outpoint_id(op: &OutPoint) -> String {
    let idx: u32 = op.index().unpack();
    format!("{}:{}", hex_encode(op.tx_hash().as_slice()), idx)
}

pub(crate) async fn occupied_outpoints(state: &FaucetState) -> std::collections::HashSet<String> {
    // Keep ALL recorded occupancies (including confirmed batches) as a
    // deliberate defence-in-depth against indexer lag / chain reorgs ever
    // offering an already-occupied outpoint again. Best-effort read; a
    // failure yields an empty set and the PRIMARY KEY on input_occupancies
    // still backstops double occupancy at persist time.
    let rows: Vec<(Vec<u8>, i64)> = match sqlx::query_as(
        "SELECT tx_hash, output_index FROM input_occupancies",
    )
    .fetch_all(&state.pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            warn!(error = %e, "failed to read input occupancies; relying on PK backstop");
            Vec::new()
        }
    };
    rows.iter()
        .map(|(h, i)| format!("{}:{}", hex_encode(h), i))
        .collect()
}

/// Gate one RPC client: chain name and pinned genesis hash must match Pudge.
pub fn verify_network(client: &CkbRpcClient) -> Result<(), PudgeError> {
    let info = client
        .get_blockchain_info()
        .map_err(|e| PudgeError::NodeUnavailable(format!("get_blockchain_info failed: {e}")))?;
    if info.chain != PUDGE_CHAIN_NAME {
        return Err(PudgeError::NetworkMismatch {
            reported: info.chain,
        });
    }
    let genesis_hash = client
        .get_block_hash(0.into())
        .map_err(|e| PudgeError::NodeUnavailable(format!("get_block_hash failed: {e}")))?
        .ok_or_else(|| PudgeError::NodeUnavailable("genesis block hash unavailable".into()))?;
    let pinned = H256::from_str(PUDGE_GENESIS_HASH.trim_start_matches("0x"))
        .map_err(|_| PudgeError::Internal("pinned genesis hash invalid".into()))?;
    if genesis_hash != pinned {
        return Err(PudgeError::GenesisMismatch {
            reported: format!("0x{}", hex_encode(genesis_hash.as_bytes())),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Public engine + node adapter
// ---------------------------------------------------------------------------

/// Real Pudge CKB transaction engine: CKB asset only; all node I/O runs on
/// blocking threads so the async sender loop is never stalled.
pub struct PudgeEngine {
    inner: Arc<PudgeInner>,
}

impl fmt::Debug for PudgeEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PudgeEngine")
            .field("rpc", &self.inner.rpc)
            .field("indexer", &self.inner.indexer)
            .finish_non_exhaustive()
    }
}

impl PudgeEngine {
    pub fn connect(cfg: &PudgeConfig) -> Result<Self, PudgeError> {
        Ok(Self {
            inner: Arc::new(PudgeInner::connect(cfg)?),
        })
    }

    /// The hot wallet address in CKB2021 (bech32m) format (safe to display).
    pub fn wallet_address(&self) -> String {
        lock_to_address(&self.inner.lock)
    }

    pub(crate) fn lock_script(&self) -> &Script {
        &self.inner.lock
    }

    pub(crate) fn inner_rpc(&self) -> String {
        self.inner.rpc.clone()
    }
}

impl TxEngine for PudgeEngine {
    fn supports(&self, asset: Asset) -> bool {
        // Real mode sends native CKB only; cWBTC claims can never be batched
        // or shown as on-chain here.
        asset == Asset::Ckb
    }

    fn build_tx<'a>(
        &'a self,
        state: &'a FaucetState,
        claims: &'a [ClaimRow],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<BuiltTx>, EngineError>> + Send + 'a>,
    > {
        // Occupancy read in async context; all node I/O on a blocking thread.
        let inner = self.inner.clone();
        Box::pin(async move {
            let occupied = occupied_outpoints(state).await;
            let claims = claims.to_vec();
            tokio::task::spawn_blocking(move || inner.build_tx_blocking(&claims, &occupied))
                .await
                .map_err(|e| EngineError::Message(format!("pudge build task failed: {e}")))?
                .map_err(|e| EngineError::Message(e.to_string()))
        })
    }
}

/// Real Pudge node adapter mapping node RPC to the sender's `RpcOutcome`
/// vocabulary. `send_transaction` re-verifies the Pudge gate before
/// broadcasting; a transport failure is "unclear" (never failure), a
/// JSON-RPC error is a definite rejection unless the node already knows the
/// transaction (Duplicate / already in pool or chain -> Accepted).
pub struct PudgeNode {
    client: CkbRpcClient,
}

impl PudgeNode {
    pub fn new(engine: &PudgeEngine) -> Self {
        Self {
            client: engine.inner.client.clone(),
        }
    }

    /// Shared node adapter for any asset built on the same gated Pudge RPC
    /// (native CKB and cWBTC batches share the exact same broadcast /
    /// status-by-hash semantics). Reuses one pooled HTTP client with explicit
    /// connect/total timeouts across calls; returns Err on invalid RPC URL
    /// instead of falling back to an unbounded-timeout client.
    pub fn from_rpc(rpc: String) -> Result<Self, PudgeError> {
        Ok(Self {
            client: new_rpc_client(&rpc, RPC_TIMEOUT)?,
        })
    }
}

impl MockNode for PudgeNode {
    fn send_transaction(&self, tx_hash: &str, tx_hex: &[u8]) -> RpcOutcome {
        if let Err(e) = verify_network(&self.client) {
            // Definite mismatch: never broadcast to a non-Pudge endpoint.
            return map_gate_error(&e);
        }
        let tx = match packed::Transaction::from_slice(tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                return RpcOutcome::Rejected(format!("persisted bytes are not a CKB transaction: {e}"))
            }
        };
        let json_tx = json::Transaction::from(tx);
        map_send_result(
            self.client
                .send_transaction(json_tx, Some(json::OutputsValidator::Passthrough)),
            tx_hash,
        )
    }

    fn tx_status(&self, tx_hash: &str) -> RpcOutcome {
        let hash = match H256::from_str(tx_hash.trim_start_matches("0x")) {
            Ok(h) => h,
            Err(e) => return RpcOutcome::Unclear(format!("bad persisted hash: {e}")),
        };
        map_status_result(self.client.get_transaction(hash))
    }
}

/// Map a Pudge gate failure for the sender vocabulary: a definite network
/// or genesis mismatch forbids broadcasting (Rejected); mere unavailability
/// keeps the unclear/timeout semantics (no send, no failure).
pub fn map_gate_error(e: &PudgeError) -> RpcOutcome {
    match e {
        PudgeError::NetworkMismatch { .. } | PudgeError::GenesisMismatch { .. } => {
            RpcOutcome::Rejected(e.to_string())
        }
        _ => RpcOutcome::Unclear(e.to_string()),
    }
}

/// Map `send_transaction` to the sender vocabulary. A JSON-RPC error is a
/// definite rejection unless the node already knows the exact transaction
/// (Duplicate / already in pool or chain -> Accepted, matching the verified
/// tool's semantics); transport errors are unclear (bytes may be received).
pub fn map_send_result(
    result: Result<H256, ckb_sdk::rpc::RpcError>,
    expected_hash: &str,
) -> RpcOutcome {
    match result {
        Ok(returned) => {
            let returned = format!("0x{}", hex_encode(returned.as_bytes()));
            if returned == expected_hash {
                RpcOutcome::Accepted
            } else {
                RpcOutcome::Rejected(format!(
                    "node returned a different hash {returned} than the persisted {expected_hash}"
                ))
            }
        }
        Err(ckb_sdk::rpc::RpcError::Rpc(e)) => {
            let msg = e.message;
            // Only the node's EXACT duplicate-pool semantics count as
            // "already known"; any other error that merely happens to
            // contain "Duplicate"/"already" stays unclear so the sender
            // reconciles by the persisted hash instead (Manager review).
            if msg.contains("already exists in transaction_pool") {
                RpcOutcome::Accepted
            } else if msg.contains("Duplicate") {
                RpcOutcome::Unclear(format!("ambiguous duplicate-class error: {msg}"))
            } else {
                RpcOutcome::Rejected(format!("node rejected: {msg}"))
            }
        }
        Err(e) => RpcOutcome::Unclear(format!("send transport error: {e}")),
    }
}

/// Map `get_transaction` to the sender vocabulary: committed => Confirmed,
/// pending/proposed => Accepted, the node-side `rejected` status => a
/// DEFINITE rejection (terminal: the node evicted the tx from the pool with
/// a reason, e.g. input conflict / RBF — the persisted bytes are dead and
/// the reason is kept as evidence), and a definitive "node has no such
/// transaction" (None, or the node-side `unknown` status) => NotFound —
/// the one signal that permits replaying the persisted bytes; transport
/// errors stay unclear and never ground a replay.
pub fn map_status_result(
    result: Result<Option<json::TransactionWithStatusResponse>, ckb_sdk::rpc::RpcError>,
) -> RpcOutcome {
    match result {
        Ok(Some(resp)) => match resp.tx_status.status {
            json::Status::Committed => RpcOutcome::Confirmed,
            json::Status::Pending | json::Status::Proposed => RpcOutcome::Accepted,
            json::Status::Rejected => RpcOutcome::Rejected(format!(
                "node rejected the transaction from its pool: {}",
                resp.tx_status.reason.unwrap_or_else(|| "no reason given".into())
            )),
            json::Status::Unknown => RpcOutcome::NotFound("node status unknown".into()),
        },
        Ok(None) => RpcOutcome::NotFound("node has no such transaction".into()),
        Err(e) => RpcOutcome::Unclear(format!("status transport error: {e}")),
    }
}

#[cfg(test)]
mod tests {
    //! Offline verification of the signing and fee logic (no network).
    use super::*;

    fn test_key() -> SecretKey {
        SecretKey::from_slice(&[0x42u8; 32]).unwrap()
    }

    fn fake_outpoint(tag: u8) -> OutPoint {
        OutPoint::new_builder()
            .tx_hash([tag; 32].pack())
            .index(0u32)
            .build()
    }

    fn witness_lock_bytes(tx: &TransactionView) -> Vec<u8> {
        let witness = tx.witnesses().get(0).unwrap();
        let witness_args = WitnessArgs::from_slice(&witness.raw_data()).unwrap();
        witness_args.lock().to_opt().unwrap().raw_data().to_vec()
    }

    fn recover_lock_args(msg: &[u8; 32], sig_bytes: &[u8]) -> Vec<u8> {
        use secp256k1::ecdsa::{RecoverableSignature, RecoveryId};
        let message = Message::from_slice(msg).unwrap();
        let recovery_id = RecoveryId::try_from(sig_bytes[64] as i32).unwrap();
        let sig = RecoverableSignature::from_compact(&sig_bytes[..64], recovery_id).unwrap();
        let pubkey = SECP256K1.recover_ecdsa(&message, &sig).unwrap();
        ckb_hash::blake2b_256(&pubkey.serialize()[..])[..20].to_vec()
    }

    fn assemble(inputs: usize, lock: &Script) -> TransactionView {
        let cell_dep = CellDep::new_builder()
            .out_point(fake_outpoint(0xcd))
            .build();
        let mut builder = TransactionBuilder::default().cell_dep(cell_dep);
        for i in 0..inputs {
            builder = builder.input(
                CellInput::new_builder()
                    .previous_output(fake_outpoint(i as u8 + 1))
                    .build(),
            );
        }
        builder = builder.output(
            CellOutput::new_builder()
                .lock(lock.clone())
                .capacity(Capacity::shannons(10_000).pack())
                .build(),
        );
        builder = builder.output_data(Bytes::new());
        builder.build()
    }

    #[test]
    fn fee_math_matches_verified_report() {
        // The verified batch tx: 569-byte signed tx, size-dominated weight.
        assert_eq!(tx_weight(569, 1_641_862), 569);
        assert_eq!(fee_for_weight(569), 569);
        // Plus the 1000-shannon margin this is exactly the reported 1,569.
        assert_eq!(fee_for_weight(569) + FEE_MARGIN_SHANNONS, 1_569);
        // cycles-dominated case uses the cycles conversion.
        assert_eq!(tx_weight(100, 1_000_000), 170);
    }

    #[test]
    fn multi_input_group_signature_recovers_wallet_key() {
        let key = test_key();
        let lock = key_to_lock(&key);
        let tx = assemble(3, &lock);
        let signed = sign_tx(tx, &key).unwrap();

        // One signed witness + empty group witnesses.
        let witnesses: Vec<packed::Bytes> = signed.witnesses().into_iter().collect();
        assert_eq!(witnesses.len(), 3);
        assert!(witnesses[1].raw_data().is_empty());
        assert!(witnesses[2].raw_data().is_empty());
        let sig_bytes = witness_lock_bytes(&signed);
        assert_eq!(sig_bytes.len(), 65);

        // Independently recompute the RFC 0026 message and recover the signer.
        let msg = sighash_message(&signed);
        assert_eq!(
            recover_lock_args(&msg, &sig_bytes),
            lock.args().raw_data().to_vec(),
            "recovered signer must be the hot wallet key"
        );
    }

    #[test]
    fn single_input_signature_recovers_wallet_key() {
        let key = test_key();
        let lock = key_to_lock(&key);
        let tx = assemble(1, &lock);
        let signed = sign_tx(tx, &key).unwrap();
        let witnesses: Vec<packed::Bytes> = signed.witnesses().into_iter().collect();
        assert_eq!(witnesses.len(), 1);
        let sig_bytes = witness_lock_bytes(&signed);
        let msg = sighash_message(&signed);
        assert_eq!(recover_lock_args(&msg, &sig_bytes), lock.args().raw_data().to_vec());
    }

    #[test]
    fn sighash_message_matches_sdk_generate_message() {
        // Cross-check our RFC 0026 message against ckb-sdk's canonical
        // implementation (review finding: the offline recovery tests alone
        // are self-referential).
        use ckb_sdk::types::{ScriptGroup, ScriptGroupType};
        use ckb_sdk::unlock::generate_message;
        let key = test_key();
        let lock = key_to_lock(&key);
        for n in [1usize, 3] {
            let tx = assemble(n, &lock);
            let padded = tx
                .as_advanced_builder()
                .set_witnesses(vec![Bytes::new().pack(); n])
                .build();
            let group = ScriptGroup {
                script: lock.clone(),
                group_type: ScriptGroupType::Lock,
                input_indices: (0..n).collect(),
                output_indices: vec![],
            };
            let sdk_msg = generate_message(&padded, &group, Bytes::from(vec![0u8; 65]))
                .expect("sdk generate_message");
            assert_eq!(
                sighash_message(&padded).as_slice(),
                sdk_msg.as_ref(),
                "n={n}: sighash message must equal ckb-sdk generate_message"
            );
        }
    }

    #[test]
    fn select_fundable_run_skips_unpayable_head() {
        // Whale claim (300k) at the head must not stall payable claims
        // behind it (review finding): the run starts at index 1.
        let outs = [300_000 * CKB_SHANNONS, 10_000 * CKB_SHANNONS, 10_000 * CKB_SHANNONS];
        let cells = [999_999_900_000u64, 1_000_000_000_000u64]; // 19,999.999 CKB
        let (s, k, used) = select_fundable_run(&outs, &cells, 1_000, 61 * CKB_SHANNONS)
            .expect("payable tail must be fundable");
        assert_eq!((s, k), (1, 2), "head whale claim skipped, one 10k claim paid");
        assert_eq!(used, 2);

        // Two payable claims behind the whale both fit when funded.
        let cells2 = [1_000_000_000_000u64, 1_010_000_000_000u64];
        let (s2, k2, _) = select_fundable_run(&outs, &cells2, 1_000, 61 * CKB_SHANNONS).unwrap();
        assert_eq!((s2, k2), (1, 3), "both tail claims paid");

        // Everything unpayable -> None (stay queued, no stall, no error).
        assert!(select_fundable_run(&outs, &cells2, 1_000, 61 * CKB_SHANNONS).is_some());
        assert!(
            select_fundable_run(
                &[300_000 * CKB_SHANNONS],
                &[10_000_000_000_000u64],
                1_000,
                61 * CKB_SHANNONS
            )
            .is_none()
        );
    }

    #[test]
    fn pinned_sighash_cell_dep_matches_sdk_genesis_resolver() {
        use ckb_sdk::{
            constants::{
                DAO_OUTPUT_LOC, GENESIS_BLOCK_HASH_TESTNET, MULTISIG_LEGACY_OUTPUT_LOC,
                SIGHASH_GROUP_OUTPUT_LOC, SIGHASH_OUTPUT_LOC,
            },
            traits::DefaultCellDepResolver,
            ScriptId,
        };
        use ckb_types::utilities::merkle_root;

        let pinned_genesis = H256::from_str(PUDGE_GENESIS_HASH.trim_start_matches("0x")).unwrap();
        assert_eq!(pinned_genesis, GENESIS_BLOCK_HASH_TESTNET);
        let hash32 = |s: &str| H256::from_str(s.trim_start_matches("0x")).unwrap().pack();

        // Verbatim Pudge genesis header and verbatim genesis tx[1] (the
        // dep-group tx) from `ckb-sdk 5.1.0` src/test-data/genesis_block.json
        // (cross-checked byte-for-byte with `https://testnet.ckb.dev` genesis).
        // Real Pudge genesis has exactly two transactions:
        // tx[0] (system scripts, ~2.3 MB of ELF data, omitted here) and tx[1].
        // `into_view_without_reset_header` keeps the real header fields so
        // `genesis.hash()` hashes the real header raw bytes.
        let header: serde_json::Value = serde_json::from_str(
            r#"{"compact_target":"0x1e015555","dao":"0x0469b82c6c1ea12e0000c16ff286230066cbed490e00000000b2b49f02fbfe06","epoch":"0x0","extra_hash":"0x0000000000000000000000000000000000000000000000000000000000000000","nonce":"0x0","number":"0x0","parent_hash":"0x0000000000000000000000000000000000000000000000000000000000000000","proposals_hash":"0x0000000000000000000000000000000000000000000000000000000000000000","timestamp":"0x172083ec170","transactions_root":"0x00e5d0a4869bc21533d7487ee2377b514245bdfca3ac30ba0710e608011760f6","version":"0x0"}"#,
        )
        .unwrap();
        let dep_group_tx: serde_json::Value = serde_json::from_str(
            r#"{"cell_deps":[{"dep_type":"code","out_point":{"index":"0x3","tx_hash":"0x8f8c79eb6671709633fe6a46de93c0fedc9c1b8a6527a18d3983879542635c9f"}},{"dep_type":"code","out_point":{"index":"0x1","tx_hash":"0x8f8c79eb6671709633fe6a46de93c0fedc9c1b8a6527a18d3983879542635c9f"}}],"header_deps":[],"inputs":[{"previous_output":{"index":"0x5","tx_hash":"0x8f8c79eb6671709633fe6a46de93c0fedc9c1b8a6527a18d3983879542635c9f"},"since":"0x0"}],"outputs":[{"capacity":"0x2b95fd500","lock":{"args":"0x","code_hash":"0x0000000000000000000000000000000000000000000000000000000000000000","hash_type":"data"},"type":null},{"capacity":"0x2b95fd500","lock":{"args":"0x","code_hash":"0x0000000000000000000000000000000000000000000000000000000000000000","hash_type":"data"},"type":null}],"outputs_data":["0x020000008f8c79eb6671709633fe6a46de93c0fedc9c1b8a6527a18d3983879542635c9f030000008f8c79eb6671709633fe6a46de93c0fedc9c1b8a6527a18d3983879542635c9f01000000","0x020000008f8c79eb6671709633fe6a46de93c0fedc9c1b8a6527a18d3983879542635c9f030000008f8c79eb6671709633fe6a46de93c0fedc9c1b8a6527a18d3983879542635c9f04000000"],"version":"0x0","witnesses":["0x55f49d7979ba246aa2f05a6e9afd25a23dc39ed9085a0b1e33b6b3bb80d34dbd4031a04ea389d6d8ff5604828889aa06a827e930a7e89411b80f6c3e1404951f00"]}"#,
        )
        .unwrap();

        // Genesis tx[0] system type scripts at the SDK's expected output slots
        // (DefaultCellDepResolver requires sighash and DAO type hashes; data
        // binaries are not needed to resolve type-hash -> cell dep mappings).
        let type_id_code =
            "0x00000000000000000000000000000000000000000000000000545950455f4944";
        assert_eq!(SIGHASH_OUTPUT_LOC.0, 0);
        assert_eq!(DAO_OUTPUT_LOC.0, 0);
        assert_eq!(MULTISIG_LEGACY_OUTPUT_LOC.0, 0);
        assert_eq!(SIGHASH_GROUP_OUTPUT_LOC, (1, 0));
        let cell = |type_script: serde_json::Value| {
            serde_json::json!({
                "capacity": "0x0",
                "lock": {"code_hash": format!("0x{}", "00".repeat(32)), "hash_type": "data", "args": "0x"},
                "type": type_script
            })
        };
        let type_script = |args: &str| {
            serde_json::json!({"code_hash": type_id_code, "hash_type": "type", "args": args})
        };
        let mut tx0_outputs = vec![cell(serde_json::Value::Null); 5];
        tx0_outputs[SIGHASH_OUTPUT_LOC.1] =
            cell(type_script("0x8536c9d5d908bd89fc70099e4284870708b6632356aad98734fcf43f6f71c304"));
        tx0_outputs[DAO_OUTPUT_LOC.1] =
            cell(type_script("0xb2a8500929d6a1294bf9bf1bf565f549fa4a5f1316a3306ad3d4783e64bcf626"));
        tx0_outputs[MULTISIG_LEGACY_OUTPUT_LOC.1] =
            cell(type_script("0xd813c1b15bd79c8321ad7f5819e5d9f659a1042b72e64659a2c092be68ea9758"));
        let outputs_data = vec!["0x"; tx0_outputs.len()];
        let tx0 = serde_json::json!({
            "version": "0x0",
            "cell_deps": [],
            "header_deps": [],
            "inputs": [{"previous_output": {"tx_hash": format!("0x{}", "00".repeat(32)), "index": "0xffffffff"}, "since": "0x0"}],
            "outputs": tx0_outputs,
            "outputs_data": outputs_data,
            "witnesses": []
        });
        let txs = vec![tx0, dep_group_tx];

        let block: json::Block = serde_json::from_value(serde_json::json!({
            "header": header,
            "uncles": [],
            "proposals": [],
            "transactions": txs,
        }))
        .unwrap();
        let genesis = packed::Block::from(block).into_view_without_reset_header();
        assert_eq!(genesis.hash(), pinned_genesis.pack());

        // Prove the verbatim tx[1] (and its witness) is committed by this real
        // header's `transactions_root`: CBMT over [raw_txs_root, witnesses_root]
        // with real tx[0] hash + real tx[0] witness hash + computed tx[1] hashes.
        // This proves tx[1] is the exact tx[1] inside `PUDGE_GENESIS_HASH`
        // without embedding tx[0]'s ~2.3 MB ELF data.
        let tx1 = &genesis.transactions()[1];
        assert_eq!(tx1.hash(), hash32(SIGHASH_DEP_TX));
        let raw_txs_root = merkle_root(&[
            hash32("0x8f8c79eb6671709633fe6a46de93c0fedc9c1b8a6527a18d3983879542635c9f"),
            tx1.hash(),
        ]);
        let witnesses_root = merkle_root(&[
            hash32("0xafe5b7ccb34df88dd4fd5a01e5198684f7b12b24ca07e2fb10635ac9ed35a36e"),
            tx1.witness_hash(),
        ]);
        assert_eq!(
            merkle_root(&[raw_txs_root, witnesses_root]),
            genesis.header().transactions_root(),
        );

        // The type script placed at SIGHASH_OUTPUT_LOC must really hash to
        // SIGHASH_TYPE_HASH (its cell data is not used for type-hash lookup).
        let sighash_type_script = genesis.transactions()[0]
            .outputs()
            .get(SIGHASH_OUTPUT_LOC.1)
            .expect("output 1")
            .type_()
            .to_opt()
            .expect("sighash type script");
        assert_eq!(sighash_type_script.calc_script_hash(), SIGHASH_TYPE_HASH.pack());

        let resolver = DefaultCellDepResolver::from_genesis(&genesis).unwrap();
        let (resolved, _) = resolver
            .get(&ScriptId::new_type(SIGHASH_TYPE_HASH))
            .expect("sighash dep resolved");
        assert_eq!(*resolved, sighash_cell_dep());
        assert_eq!(sighash_cell_dep().dep_type(), DepType::DepGroup.into());
    }

    #[tokio::test]
    async fn rpc_client_total_timeout_aborts_hung_http_response() {
        use axum::{routing::post, Json, Router};
        use std::time::Instant;

        // Handler sleeps 3s before responding; client total timeout is 150ms.
        // Asserting elapsed < 1.5s (well under the 3s handler sleep) proves the
        // client-side timeout actually fired rather than merely reading the
        // delayed response (a no-op timeout would take ~3s and fail).
        let app = Router::new().route(
            "/",
            post(|Json(req): Json<serde_json::Value>| async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                Json(serde_json::json!({"jsonrpc":"2.0","id":req["id"],"result":{}}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = new_rpc_client(&format!("http://{addr}"), Duration::from_millis(150)).unwrap();
        let t0 = Instant::now();
        let res = tokio::task::spawn_blocking(move || verify_network(&client))
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        assert!(res.is_err(), "hung RPC call must fail rather than hang");
        assert!(
            elapsed < Duration::from_millis(1500),
            "RPC timeout did not abort call before upstream response: {elapsed:?}"
        );

        // Invalid URL returns a typed error instead of panicking.
        assert!(new_rpc_client("not a url", RPC_TIMEOUT).is_err());
        handle.abort();
    }
}
