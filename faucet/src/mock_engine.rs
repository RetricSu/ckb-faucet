//! Deterministic mock transaction engine (docs/architecture.md §5/§6): turns
//! queued claims into a reviewable mock transaction drawn from the seeded
//! per-asset mock input inventory. No real node, wallet, funds or signing.
//!
//! Moved out of `sender` so the sender state machine stays engine-agnostic;
//! `sender` re-exports the pieces the existing tests and `main` use.

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::engine::{BuiltTx, EngineError, OccupiedInput, TxEngine};
use crate::{Asset, ClaimRow, FaucetState};

/// Mock fee per batch, in CKB units (capacity bookkeeping only).
pub const MOCK_FEE_BASE: i64 = 1_000;
/// Each seeded CKB mock input carries 500,000 CKB units.
pub const CKB_INPUT_CAPACITY: i64 = 500_000;
/// Each seeded cWBTC mock input carries 1,000 cWBTC (8-decimal base units).
pub const CWBTC_INPUT_AMOUNT: i64 = 1_000 * crate::CWBTC_BASE_UNIT;

/// A mock outpoint: `(tx_hash, output_index)` uniquely identifies a simulated
/// input; the occupancy table enforces it (architecture §6).
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct MockInput {
    pub id: i64,
    pub asset: String,
    pub tx_hash: Vec<u8>,
    pub output_index: i64,
    pub amount_base: i64,
}

/// Deterministic mock transaction. Field order is stable, so the serde_json
/// encoding and its sha256 hash are reproducible for review.
#[derive(Debug, Clone, Serialize)]
pub struct MockTx {
    pub version: u32,
    pub asset: String,
    pub inputs: Vec<MockOutPoint>,
    pub outputs: Vec<MockOutput>,
    pub fee_base: i64,
    pub note: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct MockOutPoint {
    pub tx_hash: String, // hex, for a readable, reviewable JSON form
    pub output_index: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MockOutput {
    pub address: String,
    pub amount_base: i64,
}

pub fn build_mock_tx(asset: &str, claims: &[ClaimRow], inputs: &[MockInput]) -> MockTx {
    MockTx {
        version: 0,
        asset: asset.to_string(),
        inputs: inputs
            .iter()
            .map(|i| MockOutPoint {
                tx_hash: hex_encode(&i.tx_hash),
                output_index: i.output_index,
            })
            .collect(),
        outputs: claims
            .iter()
            .map(|c| MockOutput {
                address: c.address.clone(),
                amount_base: c.amount_base,
            })
            .collect(),
        fee_base: MOCK_FEE_BASE,
        note: "faucet-local-mock-tx",
    }
}

/// Deterministic mock hash: sha256 over the canonical JSON bytes.
pub fn mock_tx_hash(tx: &MockTx) -> (String, Vec<u8>) {
    let bytes = serde_json::to_vec(tx).expect("mock tx serializes");
    let digest = Sha256::digest(&bytes);
    (hex_encode(&digest), bytes)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn seeded_outpoint(seed: &str, asset: &str, index: u32) -> Vec<u8> {
    // Deterministic per (seed, asset, index): sha256(seed | asset | index).
    let mut h = Sha256::new();
    h.update(seed.as_bytes());
    h.update(b"|");
    h.update(asset.as_bytes());
    h.update(b"|");
    h.update(index.to_le_bytes());
    h.finalize().to_vec()
}

/// Seed the per-asset mock input inventory (only if empty, so restarts do not
/// duplicate inputs). Deterministic outpoints from `seed`.
pub async fn seed_mock_inputs(
    state: &FaucetState,
    seed: &str,
    ckb_inputs: u32,
    cwbtc_inputs: u32,
) -> Result<(), sqlx::Error> {
    let now = (state.now)();
    for (asset, count, amount_base) in [
        ("ckb", ckb_inputs, CKB_INPUT_CAPACITY),
        ("cwbtc", cwbtc_inputs, CWBTC_INPUT_AMOUNT),
    ] {
        let existing: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM mock_inputs WHERE asset = ?")
                .bind(asset)
                .fetch_one(&state.pool)
                .await?;
        if existing > 0 {
            continue;
        }
        for i in 0..count {
            sqlx::query(
                "INSERT INTO mock_inputs (asset, tx_hash, output_index, amount_base, created_at) \
                 VALUES (?, ?, 0, ?, ?)",
            )
            .bind(asset)
            .bind(seeded_outpoint(seed, asset, i))
            .bind(amount_base)
            .bind(now)
            .execute(&state.pool)
            .await?;
        }
    }
    Ok(())
}

/// Mock engine: funds batches from the seeded mock inventory. Supports both
/// assets; input-limited batching takes the longest id-ordered prefix the
/// unoccupied inventory can still cover (the rest stays queued).
pub struct MockEngine;

impl MockEngine {
    pub fn new() -> Self {
        Self
    }
}

impl TxEngine for MockEngine {
    fn supports(&self, _asset: Asset) -> bool {
        true
    }

    fn build_tx<'a>(
        &'a self,
        state: &'a FaucetState,
        claims: &'a [ClaimRow],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<BuiltTx>, EngineError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let Some(first) = claims.first() else {
                return Ok(None);
            };
            let asset = Asset::parse(&first.asset)
                .map_err(|e| EngineError::Message(format!("mock engine: {e}")))?;
            let total_available: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(mi.amount_base), 0) FROM mock_inputs mi \
                 WHERE mi.asset = ? AND NOT EXISTS (\
                     SELECT 1 FROM input_occupancies io \
                     WHERE io.tx_hash = mi.tx_hash AND io.output_index = mi.output_index)",
            )
            .bind(asset.as_str())
            .fetch_one(&state.pool)
            .await
            .map_err(|e| EngineError::Message(format!("mock inventory query failed: {e}")))?;
            let fee = if asset == Asset::Ckb { MOCK_FEE_BASE } else { 0 };
            let mut acc = 0i64;
            let mut take = 0usize;
            for c in claims {
                if acc + c.amount_base + fee > total_available {
                    break;
                }
                acc += c.amount_base;
                take += 1;
            }
            if take == 0 {
                return Ok(None); // inventory exhausted: keep claims queued
            }
            let claims = &claims[..take];
            let needed = acc + fee;
            let Some(inputs) = pick_inputs(state, asset, needed).await? else {
                return Ok(None);
            };

            // Deterministic mock tx; reproducible after persistence for review.
            let tx = build_mock_tx(asset.as_str(), claims, &inputs);
            let (tx_hash, tx_hex) = mock_tx_hash(&tx);
            Ok(Some(BuiltTx {
                claim_ids: claims.iter().map(|c| c.id).collect(),
                tx_hash,
                tx_hex,
                inputs: inputs
                    .iter()
                    .map(|i| OccupiedInput {
                        tx_hash: i.tx_hash.clone(),
                        output_index: i.output_index,
                    })
                    .collect(),
            }))
        })
    }
}

impl Default for MockEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Select unoccupied mock inputs for `asset`, oldest first, until their sum
/// covers `needed`. None if the inventory cannot cover it.
async fn pick_inputs(
    state: &FaucetState,
    asset: Asset,
    needed: i64,
) -> Result<Option<Vec<MockInput>>, EngineError> {
    let rows: Vec<MockInput> = sqlx::query_as(
        "SELECT mi.id, mi.asset, mi.tx_hash, mi.output_index, mi.amount_base \
         FROM mock_inputs mi \
         WHERE mi.asset = ? AND NOT EXISTS (\
             SELECT 1 FROM input_occupancies io \
             WHERE io.tx_hash = mi.tx_hash AND io.output_index = mi.output_index) \
         ORDER BY mi.id",
    )
    .bind(asset.as_str())
    .fetch_all(&state.pool)
    .await
    .map_err(|e| EngineError::Message(format!("mock input pick failed: {e}")))?;
    let mut picked = Vec::new();
    let mut sum = 0i64;
    for input in rows {
        sum += input.amount_base;
        picked.push(input);
        if sum >= needed {
            return Ok(Some(picked));
        }
    }
    Ok(None)
}
