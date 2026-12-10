//! Transaction engine abstraction (docs/architecture.md §5/§6). An engine
//! turns a slice of queued claims of ONE asset into a fully signed,
//! ready-to-broadcast transaction plus the exact input outpoints it spends.
//! Engines own asset-specific concerns (mock inventory vs real Pudge live
//! cells, fee policy, signing); `sender` owns the shared state machine:
//! persistence of tx + membership + input occupancy BEFORE any broadcast,
//! recovery by the original hash and bytes, and claim status transitions.
//!
//! `build_tx` is called OUTSIDE any SQLite write transaction and must do all
//! node RPC there. Returning `Ok(None)` means "cannot fund these claims
//! right now": they stay queued and are retried on a later tick. `Err` is a
//! construction/validation failure; the tick logs it and the claims also
//! stay queued (nothing is ever partially persisted).

use std::fmt;
use std::pin::Pin;

use crate::{Asset, ClaimRow, FaucetState};

/// One input outpoint to occupy in `input_occupancies` (architecture §6:
/// unique outpoint is the last line of defence against double-spending an
/// input in two batches).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OccupiedInput {
    pub tx_hash: Vec<u8>,
    pub output_index: i64,
}

/// A signed, persisted-before-broadcast transaction for one batch.
#[derive(Debug, Clone)]
pub struct BuiltTx {
    /// The claims that are this batch's members (engine-decided prefix).
    pub claim_ids: Vec<i64>,
    /// Transaction hash, hex-encoded WITH the `0x` prefix for real CKB txs
    /// (mock txs keep their plain-hex deterministic mock hash).
    pub tx_hash: String,
    /// The exact bytes ever sent to the node: for real CKB the molecule-
    /// serialized signed transaction; for the mock the canonical JSON.
    pub tx_hex: Vec<u8>,
    pub inputs: Vec<OccupiedInput>,
}

/// Why a transaction could not be constructed. Funds-related scarcity is NOT
/// an error — engines return `Ok(None)` for it so claims stay queued.
#[derive(Debug)]
pub enum EngineError {
    /// Unsupported asset, invalid recipient output, or an internal/node
    /// failure. Carries a redaction-safe message (never key material, never
    /// secrets).
    Message(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::Message(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for EngineError {}

/// Transaction construction + signing per asset. Implementations:
/// `mock_engine::MockEngine` (deterministic local mock, both assets) and
/// `pudge::PudgeEngine` (real native CKB on Pudge via ckb-sdk, CKB only).
pub trait TxEngine: Send + Sync {
    /// Which assets this engine can ever build transactions for. The sender
    /// skips the others entirely, so e.g. in real Pudge CKB mode no cWBTC
    /// claim can ever be batched, broadcast or shown as on-chain.
    fn supports(&self, asset: Asset) -> bool;

    /// Build and sign one transaction for the longest prefix of `claims`
    /// (all the same asset) the engine can currently fund, or `None` if it
    /// cannot fund even the first claim. Must perform node RPC outside any
    /// database write transaction (the sender guarantees none is open).
    /// Boxed future so the trait stays object-safe for `Arc<dyn TxEngine>`.
    fn build_tx<'a>(
        &'a self,
        state: &'a FaucetState,
        claims: &'a [ClaimRow],
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Option<BuiltTx>, EngineError>> + Send + 'a>>;
}
