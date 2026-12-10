//! Local mock sender (docs/architecture.md §5/§6): batches queued claims per
//! asset, builds a deterministic mock transaction, persists tx + membership +
//! input occupancy BEFORE calling the mock RPC (the call runs outside the
//! write transaction), then drives claims through
//! queued -> batched -> broadcast -> confirmed.
//!
//! Deterministic mock RPC only: no real node, wallet, funds, signatures or
//! deployment. An unclear RPC result keeps the original hash and occupancy
//! (minimal protection; full restart-replay and fault matrices are out of
//! scope for this task).
//!
//! The mock transaction hash is `sha256(JSON(tx))` — reviewable: re-serialize
//! the stored `tx_hex` bytes and re-hash. A production sender would use CKB's
//! blake2b-256 over real transaction bytes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{Asset, ClaimRow, FaucetState};

/// Mock fee per batch, in CKB units (capacity bookkeeping only).
pub const MOCK_FEE_BASE: i64 = 1_000;
/// Each seeded CKB mock input carries 500,000 CKB units.
pub const CKB_INPUT_CAPACITY: i64 = 500_000;
/// Each seeded cWBTC mock input carries 1,000 cWBTC (8-decimal base units).
pub const CWBTC_INPUT_AMOUNT: i64 = 1_000 * crate::CWBTC_BASE_UNIT;

#[derive(Debug, Clone)]
pub struct SenderConfig {
    /// Max recipients per batch, per asset (architecture §5: configurable).
    pub max_recipients: usize,
    /// Short poll interval for the background loop.
    pub poll_interval: Duration,
    /// Mock node confirms a broadcast tx this long after accepting it.
    pub confirm_after: Duration,
}

impl Default for SenderConfig {
    fn default() -> Self {
        Self {
            max_recipients: 100,
            poll_interval: Duration::from_millis(500),
            confirm_after: Duration::from_millis(500),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcOutcome {
    /// send: node accepted the tx; status: tx is accepted but not confirmed.
    Accepted,
    /// status: tx reached the mock confirmation threshold.
    Confirmed,
    /// Definite rejection (would need human review; state is left untouched).
    Rejected(String),
    /// Timeout / unknown: never treated as failure (architecture §6).
    Unclear(String),
}

/// Deterministic mock RPC. Implementations must be side-effect-free apart from
/// their own bookkeeping: the sender persists everything before calling in.
pub trait MockNode: Send + Sync {
    fn send_transaction(&self, tx_hash: &str, tx_hex: &[u8]) -> RpcOutcome;
    fn tx_status(&self, tx_hash: &str) -> RpcOutcome;
}

/// The built-in deterministic local node: every send is accepted; a tx
/// confirms exactly `confirm_after` after acceptance.
pub struct LocalNode {
    confirm_after: Duration,
    accepted: Mutex<HashMap<String, Instant>>,
}

impl LocalNode {
    pub fn new(confirm_after: Duration) -> Self {
        Self {
            confirm_after,
            accepted: Mutex::new(HashMap::new()),
        }
    }
}

impl MockNode for LocalNode {
    fn send_transaction(&self, tx_hash: &str, _tx_hex: &[u8]) -> RpcOutcome {
        self.accepted
            .lock()
            .unwrap()
            .insert(tx_hash.to_string(), Instant::now());
        RpcOutcome::Accepted
    }

    fn tx_status(&self, tx_hash: &str) -> RpcOutcome {
        match self.accepted.lock().unwrap().get(tx_hash) {
            Some(t) if t.elapsed() >= self.confirm_after => RpcOutcome::Confirmed,
            Some(_) => RpcOutcome::Accepted,
            None => RpcOutcome::Unclear("unknown tx".into()),
        }
    }
}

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

fn hex_encode(bytes: &[u8]) -> String {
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

#[derive(Debug, Default, Clone, Copy)]
pub struct TickReport {
    pub batches_created: usize,
    pub batches_broadcast: usize,
    pub batches_confirmed: usize,
}

/// Runs one sender tick against the database. Safe to call concurrently and
/// to call in a retry loop: every mutation happens in a short
/// `BEGIN IMMEDIATE` write transaction, with the claim-status guard and the
/// outpoint PRIMARY KEY as the final defences against double-picking.
pub struct Sender {
    pub state: Arc<FaucetState>,
    pub node: Arc<dyn MockNode>,
    pub cfg: SenderConfig,
}

impl Sender {
    pub fn new(state: Arc<FaucetState>, node: Arc<dyn MockNode>, cfg: SenderConfig) -> Self {
        Self { state, node, cfg }
    }

    pub async fn tick(&self) -> Result<TickReport, sqlx::Error> {
        let mut report = TickReport::default();
        // 1. Confirm broadcast batches (read outside the txn, update inside).
        let pending: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, tx_hash FROM batches WHERE status = 'broadcast' ORDER BY id")
                .fetch_all(&self.state.pool)
                .await?;
        for (batch_id, tx_hash) in pending {
            if self.node.tx_status(&tx_hash) == RpcOutcome::Confirmed {
                self.update_batch_status(batch_id, "confirmed", "confirmed")
                    .await?;
                report.batches_confirmed += 1;
            }
        }

        // 2. Retry batches stuck at 'batched' (their first send was unclear or
        //    never ran): resend the SAME persisted bytes, never a rebuilt tx.
        let stuck: Vec<(i64, String, Vec<u8>)> = sqlx::query_as(
            "SELECT id, tx_hash, tx_hex FROM batches WHERE status = 'batched' ORDER BY id",
        )
        .fetch_all(&self.state.pool)
        .await?;
        for (batch_id, tx_hash, tx_hex) in stuck {
            if self.node.send_transaction(&tx_hash, &tx_hex) == RpcOutcome::Accepted {
                self.mark_broadcast(batch_id).await?;
                report.batches_broadcast += 1;
            }
            // Rejected / Unclear: keep the original hash and occupancy.
        }

        // 3. Build one new batch per asset, oldest queued claims first.
        for asset in [Asset::Ckb, Asset::Cwbtc] {
            if self.build_batch(asset).await? {
                report.batches_created += 1;
            }
        }
        Ok(report)
    }

    /// Background loop for the normal server entry point.
    pub async fn run(self: Arc<Self>) {
        let mut interval = tokio::time::interval(self.cfg.poll_interval);
        loop {
            interval.tick().await;
            if let Err(e) = self.tick().await {
                eprintln!("faucet sender tick error: {e}");
            }
        }
    }

    async fn update_batch_status(
        &self,
        batch_id: i64,
        batch_status: &str,
        claim_status: &str,
    ) -> Result<(), sqlx::Error> {
        let now = (self.state.now)();
        let mut tx = self.state.pool.begin_with("BEGIN IMMEDIATE").await?;
        let result = async {
            sqlx::query("UPDATE batches SET status = ?, confirmed_at = ? WHERE id = ? AND status = 'broadcast'")
                .bind(batch_status)
                .bind(now)
                .bind(batch_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE claims SET status = ? WHERE batch_id = ? AND status = 'broadcast'")
                .bind(claim_status)
                .bind(batch_id)
                .execute(&mut *tx)
                .await?;
            Ok::<_, sqlx::Error>(())
        }
        .await;
        finish_tx(tx, result).await
    }

    async fn mark_broadcast(&self, batch_id: i64) -> Result<(), sqlx::Error> {
        let now = (self.state.now)();
        let mut tx = self.state.pool.begin_with("BEGIN IMMEDIATE").await?;
        let result = async {
            sqlx::query("UPDATE batches SET status = 'broadcast', broadcast_at = ? WHERE id = ? AND status = 'batched'")
                .bind(now)
                .bind(batch_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE claims SET status = 'broadcast' WHERE batch_id = ? AND status = 'batched'")
                .bind(batch_id)
                .execute(&mut *tx)
                .await?;
            Ok::<_, sqlx::Error>(())
        }
        .await;
        finish_tx(tx, result).await
    }

    /// Try to build one batch for `asset`. Returns true if a batch was created
    /// (and its send attempted). Insufficient inventory leaves claims queued.
    async fn build_batch(&self, asset: Asset) -> Result<bool, sqlx::Error> {
        // Reads outside the write transaction (architecture §4: only local
        // validation and short writes hold the SQLite write lock).
        let claims = self.oldest_queued(asset).await?;
        if claims.is_empty() {
            return Ok(false);
        }
        // Input-limited batching: take the longest id-ordered prefix the
        // unoccupied inventory can still cover; the rest stays queued.
        let total_available: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(mi.amount_base), 0) FROM mock_inputs mi \
             WHERE mi.asset = ? AND NOT EXISTS (\
                 SELECT 1 FROM input_occupancies io \
                 WHERE io.tx_hash = mi.tx_hash AND io.output_index = mi.output_index)",
        )
        .bind(asset.as_str())
        .fetch_one(&self.state.pool)
        .await?;
        let fee = if asset == Asset::Ckb { MOCK_FEE_BASE } else { 0 };
        let mut acc = 0i64;
        let mut take = 0usize;
        for c in &claims {
            if acc + c.amount_base + fee > total_available {
                break;
            }
            acc += c.amount_base;
            take += 1;
        }
        if take == 0 {
            return Ok(false); // inventory exhausted: keep claims queued
        }
        let claims = &claims[..take];
        let needed = acc + fee;
        let inputs = self
            .pick_inputs(asset, needed)
            .await?
            .expect("prefix covered => inputs exist");

        // Deterministic mock tx; built before the txn, reproducible after.
        let tx = build_mock_tx(asset.as_str(), &claims, &inputs);
        let (tx_hash, tx_hex) = mock_tx_hash(&tx);

        // Short write transaction: create the batch, atomically claim the
        // queued rows, occupy the inputs. Any race (concurrent tick took the
        // claims, or an input) aborts the whole batch — nothing partial.
        let claim_ids: Vec<i64> = claims.iter().map(|c| c.id).collect();
        let batch_id = match self
            .persist_batch(asset, &tx_hash, &tx_hex, &claim_ids, &inputs)
            .await
        {
            Ok(id) => id,
            Err(BatchError::Race) => return Ok(false), // someone else got them first
            Err(BatchError::Sqlx(e)) => return Err(e),
        };

        // Mock RPC call OUTSIDE the write transaction (architecture §4/§6):
        // persistence already happened, so only the already-stored bytes are
        // ever "sent".
        match self.node.send_transaction(&tx_hash, &tx_hex) {
            RpcOutcome::Accepted => {
                self.mark_broadcast(batch_id).await?;
                Ok(true)
            }
            // Unclear/Rejected: keep tx_hash, membership and occupancy; the
            // next tick retries the same persisted bytes (step 2 of tick()).
            _ => Ok(true),
        }
    }

    async fn oldest_queued(&self, asset: Asset) -> Result<Vec<ClaimRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, \
             amount_base, source_ip, status, created_at, batch_id \
             FROM claims WHERE status = 'queued' AND asset = ? ORDER BY id LIMIT ?",
        )
        .bind(asset.as_str())
        .bind(self.cfg.max_recipients as i64)
        .fetch_all(&self.state.pool)
        .await
    }

    /// Select unoccupied mock inputs for `asset`, oldest first, until their
    /// sum covers `needed`. None if the inventory cannot cover it.
    async fn pick_inputs(
        &self,
        asset: Asset,
        needed: i64,
    ) -> Result<Option<Vec<MockInput>>, sqlx::Error> {
        let rows: Vec<MockInput> = sqlx::query_as(
            "SELECT mi.id, mi.asset, mi.tx_hash, mi.output_index, mi.amount_base \
             FROM mock_inputs mi \
             WHERE mi.asset = ? AND NOT EXISTS (\
                 SELECT 1 FROM input_occupancies io \
                 WHERE io.tx_hash = mi.tx_hash AND io.output_index = mi.output_index) \
             ORDER BY mi.id",
        )
        .bind(asset.as_str())
        .fetch_all(&self.state.pool)
        .await?;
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

    async fn persist_batch(
        &self,
        asset: Asset,
        tx_hash: &str,
        tx_hex: &[u8],
        claim_ids: &[i64],
        inputs: &[MockInput],
    ) -> Result<i64, BatchError> {
        let now = (self.state.now)();
        let mut tx = self
            .state
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(BatchError::Sqlx)?;
        let result = async {
            let batch_id: i64 = sqlx::query(
                "INSERT INTO batches (asset, tx_hash, tx_hex, status, created_at) \
                 VALUES (?, ?, ?, 'batched', ?)",
            )
            .bind(asset.as_str())
            .bind(tx_hash)
            .bind(tx_hex)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .last_insert_rowid();

            // Atomic pick: exactly the rows still queued become this batch's
            // members. A concurrent tick that got there first makes this
            // update touch fewer rows -> whole batch aborts.
            let mut marks = 0u64;
            for &claim_id in claim_ids {
                marks += sqlx::query(
                    "UPDATE claims SET status = 'batched', batch_id = ? \
                     WHERE id = ? AND status = 'queued'",
                )
                .bind(batch_id)
                .bind(claim_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            }
            if marks != claim_ids.len() as u64 {
                return Err(BatchError::Race);
            }

            // Occupy every input; the outpoint PRIMARY KEY backstops this even
            // if two ticks somehow picked the same input.
            for input in inputs {
                sqlx::query(
                    "INSERT INTO input_occupancies (batch_id, tx_hash, output_index, created_at) \
                     VALUES (?, ?, ?, ?)",
                )
                .bind(batch_id)
                .bind(&input.tx_hash[..])
                .bind(input.output_index)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            Ok(batch_id)
        }
        .await;

        match result {
            Ok(batch_id) => {
                tx.commit().await.map_err(BatchError::Sqlx)?;
                Ok(batch_id)
            }
            Err(BatchError::Sqlx(e)) if is_unique_violation(&e) => {
                let _ = tx.rollback().await;
                Err(BatchError::Race)
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }
}

/// True for SQLite UNIQUE / PRIMARY KEY violations (codes 2067/1555): a
/// racing tick won the claims or the inputs, so this batch is dropped whole.
fn is_unique_violation(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::Database(d) => {
            d.code().map(|c| c == "2067" || c == "1555").unwrap_or(false)
                || d.message().contains("UNIQUE constraint")
        }
        _ => false,
    }
}

enum BatchError {
    Sqlx(sqlx::Error),
    Race,
}

impl From<sqlx::Error> for BatchError {
    fn from(e: sqlx::Error) -> Self {
        BatchError::Sqlx(e)
    }
}

async fn finish_tx(
    tx: sqlx::Transaction<'static, sqlx::Sqlite>,
    result: Result<(), sqlx::Error>,
) -> Result<(), sqlx::Error> {
    let tx = tx;
    match result {
        Ok(()) => tx.commit().await,
        Err(e) => {
            let _ = tx.rollback().await;
            Err(e)
        }
    }
}
