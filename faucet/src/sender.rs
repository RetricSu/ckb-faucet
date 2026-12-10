//! Local mock sender (docs/architecture.md §5/§6): batches queued claims per
//! asset, builds a deterministic mock transaction, persists tx + membership +
//! input occupancy BEFORE calling the mock RPC (the call runs outside the
//! write transaction), then drives claims through
//! queued -> batched -> broadcast -> confirmed.
//!
//! Restart / broadcast-fault recovery: persisted batches in `batched` or
//! `broadcast` are reconciled against the node by hash FIRST. Confirmed ->
//! advance the whole batch; accepted -> adopt `broadcast` (or just keep
//! tracking); definite rejection / input conflict -> terminal `rejected`
//! marker with the reason kept as evidence (claims -> `failed`, occupancy
//! kept, never re-batched); the node definitively reporting the hash NOT
//! FOUND -> replay the SAME persisted bytes, but only after a growing
//! backoff (never a short-poll resubmit); a status TIMEOUT / temporarily
//! unavailable result keeps the original state, hash and occupancy, is
//! recorded as evidence, and only polls again — it never grounds a resend.
//! The original hash and transaction bytes are never rewritten and claims
//! are never regrouped into a second batch.
//!
//! Deterministic mock RPC only: no real node, wallet, funds, signatures or
//! deployment.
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
    /// Replay spacing base: a batch whose RPC result is unclear is re-sent
    /// (same persisted bytes) only after `replay_base`, then `replay_base *
    /// 2`, `* 4`, ... capped at `replay_max` (architecture §6: controlled
    /// replay, never a short-poll resubmit storm).
    pub replay_base: Duration,
    /// Replay spacing cap.
    pub replay_max: Duration,
}

impl Default for SenderConfig {
    fn default() -> Self {
        Self {
            max_recipients: 100,
            poll_interval: Duration::from_millis(500),
            confirm_after: Duration::from_millis(500),
            replay_base: Duration::from_secs(30),
            replay_max: Duration::from_secs(900),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcOutcome {
    /// send: node accepted the tx; status: tx is accepted but not confirmed.
    Accepted,
    /// status: tx reached the mock confirmation threshold.
    Confirmed,
    /// status ONLY: the node definitively reports it has no transaction with
    /// this hash (neither mempool nor chain). This — and only this — is the
    /// signal that permits replaying the persisted bytes, per the backoff.
    NotFound(String),
    /// Definite rejection (would need human review; state is left untouched).
    Rejected(String),
    /// Timeout / temporarily unavailable: never treated as failure
    /// (architecture §6), and never grounds for a replay of its own — the
    /// sender keeps the original state, hash and occupancy and just polls
    /// the status again on the next tick.
    Unclear(String),
}

/// Deterministic mock RPC. Implementations must be side-effect-free apart from
/// their own bookkeeping: the sender persists everything before calling in.
/// `send_transaction` never returns `NotFound` (that is a status-only result).
pub trait MockNode: Send + Sync {
    fn send_transaction(&self, tx_hash: &str, tx_hex: &[u8]) -> RpcOutcome;
    /// Query by hash. `Unclear` means timeout / temporarily unavailable;
    /// `NotFound` means the node definitively has no such transaction.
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
            // The deterministic node keeps every tx it ever accepted, so an
            // unknown hash is a DEFINITE not-found (never a timeout).
            None => RpcOutcome::NotFound("unknown tx".into()),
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

#[derive(Debug, sqlx::FromRow)]
struct PendingBatch {
    id: i64,
    status: String,
    tx_hash: String,
    tx_hex: Vec<u8>,
    send_attempts: i64,
    last_send_at: Option<i64>,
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

/// Outcome of one (re)send attempt, recorded as evidence on the batch row.
const OUTCOME_ACCEPTED: &str = "send accepted by node";

#[derive(Debug, Default, Clone, Copy)]
pub struct TickReport {
    pub batches_created: usize,
    pub batches_broadcast: usize,
    pub batches_confirmed: usize,
    /// Definite rejection / input conflict observed for a persisted batch.
    pub batches_rejected: usize,
    /// Unclear batches that were due for a spaced replay this tick.
    pub replays: usize,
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
        self.reconcile(&mut report).await?;
        // Build one new batch per asset, oldest queued claims first. Claims of
        // a rejected batch are 'failed', never 'queued', so they cannot be
        // regrouped into a second transaction.
        for asset in [Asset::Ckb, Asset::Cwbtc] {
            if self.build_batch(asset, &mut report).await? {
                report.batches_created += 1;
            }
        }
        Ok(report)
    }

    /// Recovery for every persisted batch still in flight (`batched` or
    /// `broadcast`, not terminally rejected), architecture §6: query the node
    /// for the persisted hash FIRST and act on what is verifiable.
    async fn reconcile(&self, report: &mut TickReport) -> Result<(), sqlx::Error> {
        // Reads outside the write transaction (architecture §4); the original
        // tx_hash and tx_hex are the only things ever (re)sent.
        let pending: Vec<PendingBatch> = sqlx::query_as(
            "SELECT id, status, tx_hash, tx_hex, send_attempts, last_send_at FROM batches \
             WHERE status IN ('batched','broadcast') AND rejected_at IS NULL ORDER BY id",
        )
        .fetch_all(&self.state.pool)
        .await?;
        for b in pending {
            match self.node.tx_status(&b.tx_hash) {
                RpcOutcome::Confirmed => {
                    // Applies to both 'batched' (the node accepted the tx even
                    // though our send result was lost) and 'broadcast'.
                    self.confirm_batch(b.id).await?;
                    report.batches_confirmed += 1;
                }
                RpcOutcome::Accepted => {
                    if b.status == "batched" {
                        // The node has the tx; adopt broadcast WITHOUT resending.
                        self.mark_broadcast(b.id, "node already accepted; adopted on recovery", false)
                            .await?;
                        report.batches_broadcast += 1;
                    } else {
                        // Already tracked as broadcast: just keep polling.
                        self.note_outcome(b.id, "accepted by node; still tracking").await?;
                    }
                }
                RpcOutcome::Rejected(reason) => {
                    self.record_rejection(b.id, &reason).await?;
                    report.batches_rejected += 1;
                }
                RpcOutcome::NotFound(why) => {
                    // The one signal that permits replaying the persisted
                    // bytes — and only after the backoff, so a short poll
                    // never resubmits.
                    if self.due_for_replay(b.send_attempts, b.last_send_at) {
                        report.replays += 1;
                        self.replay(&b, &format!("not found: {why}"), report)
                            .await?;
                    } else {
                        self.note_outcome(
                            b.id,
                            &format!("not found: {why}; replay backoff"),
                        )
                        .await?;
                    }
                }
                RpcOutcome::Unclear(reason) => {
                    // Status timeout / temporarily unavailable: record it and
                    // keep the original state, hash and occupancy. A timeout
                    // never grounds a resend — keep polling the status by the
                    // original hash; only a definite NotFound can replay.
                    self.note_outcome(
                        b.id,
                        &format!("status timeout: {reason}; keeping state, no resend"),
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    /// Spaced replay of the SAME persisted bytes for a batch whose hash the
    /// node definitively reports as NOT FOUND. Definite rejection is recorded
    /// as terminal; another unclear result just backs off further.
    async fn replay(
        &self,
        b: &PendingBatch,
        why: &str,
        report: &mut TickReport,
    ) -> Result<(), sqlx::Error> {
        match self.node.send_transaction(&b.tx_hash, &b.tx_hex) {
            RpcOutcome::Accepted => {
                if b.status == "batched" {
                    self.mark_broadcast(b.id, &format!("{why}; replay accepted"), true)
                        .await?;
                } else {
                    // Already 'broadcast': the replay only reconciles the node.
                    self.note_send(b.id, &format!("{why}; replay accepted")).await?;
                }
                report.batches_broadcast += 1;
            }
            RpcOutcome::Confirmed => {
                // A mock node may confirm instantly on resend.
                self.note_send(b.id, &format!("{why}; replay confirmed")).await?;
                self.confirm_batch(b.id).await?;
                report.batches_confirmed += 1;
            }
            RpcOutcome::Rejected(reason) => {
                self.record_rejection(b.id, &reason).await?;
                report.batches_rejected += 1;
            }
            RpcOutcome::Unclear(reason) => {
                self.note_send(b.id, &format!("{why}; replay unclear: {reason}"))
                    .await?;
            }
            // A send must not report NotFound; treat it like an unclear result.
            RpcOutcome::NotFound(reason) => {
                self.note_send(b.id, &format!("{why}; replay returned not-found: {reason}"))
                    .await?;
            }
        }
        Ok(())
    }

    /// Growing replay spacing: never resubmit on every short poll. A batch
    /// that was persisted but never sent (crash window: `last_send_at` NULL)
    /// retries on the first tick; after that attempt `n` waits
    /// `min(replay_base * 2^(n-1), replay_max)`.
    fn due_for_replay(&self, send_attempts: i64, last_send_at: Option<i64>) -> bool {
        let Some(last) = last_send_at else {
            return true;
        };
        if send_attempts <= 0 {
            return true;
        }
        let shift = (send_attempts - 1).min(20) as u32;
        let backoff = self
            .cfg
            .replay_base
            .as_secs()
            .saturating_mul(1u64 << shift)
            .min(self.cfg.replay_max.as_secs()) as i64;
        (self.state.now)() - last >= backoff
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

    /// A persisted batch reached the node's confirmation threshold: advance
    /// the whole batch and its members. Works from both 'batched' (send
    /// result lost but the node accepted) and 'broadcast'.
    async fn confirm_batch(&self, batch_id: i64) -> Result<(), sqlx::Error> {
        let now = (self.state.now)();
        let mut tx = self.state.pool.begin_with("BEGIN IMMEDIATE").await?;
        let result = async {
            sqlx::query(
                "UPDATE batches SET status = 'confirmed', confirmed_at = ?, \
                 last_rpc_outcome = 'confirmed by node' \
                 WHERE id = ? AND status IN ('batched','broadcast')",
            )
            .bind(now)
            .bind(batch_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE claims SET status = 'confirmed' \
                 WHERE batch_id = ? AND status IN ('batched','broadcast')",
            )
            .bind(batch_id)
            .execute(&mut *tx)
            .await?;
            Ok::<_, sqlx::Error>(())
        }
        .await;
        finish_tx(tx, result).await
    }

    /// Adopt the broadcast state. `sent` additionally records a (re)send
    /// attempt (evidence + replay spacing bookkeeping).
    async fn mark_broadcast(
        &self,
        batch_id: i64,
        evidence: &str,
        sent: bool,
    ) -> Result<(), sqlx::Error> {
        let now = (self.state.now)();
        let mut tx = self.state.pool.begin_with("BEGIN IMMEDIATE").await?;
        let result = async {
            if sent {
                sqlx::query(
                    "UPDATE batches SET status = 'broadcast', broadcast_at = COALESCE(broadcast_at, ?), \
                     send_attempts = send_attempts + 1, last_send_at = ?, last_rpc_outcome = ? \
                     WHERE id = ? AND status = 'batched'",
                )
                .bind(now)
                .bind(now)
                .bind(evidence)
                .bind(batch_id)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query(
                    "UPDATE batches SET status = 'broadcast', broadcast_at = COALESCE(broadcast_at, ?), \
                     last_rpc_outcome = ? WHERE id = ? AND status = 'batched'",
                )
                .bind(now)
                .bind(evidence)
                .bind(batch_id)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query(
                "UPDATE claims SET status = 'broadcast' WHERE batch_id = ? AND status = 'batched'",
            )
            .bind(batch_id)
            .execute(&mut *tx)
            .await?;
            Ok::<_, sqlx::Error>(())
        }
        .await;
        finish_tx(tx, result).await
    }

    /// Definite rejection or input conflict: terminal for the recovery loop
    /// (rejected_at IS NOT NULL excludes the batch forever), with the reason
    /// kept as evidence. The original hash, bytes and input occupancy stay
    /// untouched for human review; members become 'failed' and are never
    /// regrouped into a new batch.
    async fn record_rejection(&self, batch_id: i64, reason: &str) -> Result<(), sqlx::Error> {
        let now = (self.state.now)();
        let mut tx = self.state.pool.begin_with("BEGIN IMMEDIATE").await?;
        let result = async {
            sqlx::query(
                "UPDATE batches SET rejected_at = ?, rejection_reason = ?, last_rpc_outcome = ? \
                 WHERE id = ?",
            )
            .bind(now)
            .bind(reason)
            .bind(format!("rejected: {reason}"))
            .bind(batch_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE claims SET status = 'failed' \
                 WHERE batch_id = ? AND status IN ('batched','broadcast')",
            )
            .bind(batch_id)
            .execute(&mut *tx)
            .await?;
            Ok::<_, sqlx::Error>(())
        }
        .await;
        finish_tx(tx, result).await
    }

    /// Record the observed RPC outcome as evidence without touching state.
    async fn note_outcome(&self, batch_id: i64, outcome: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE batches SET last_rpc_outcome = ? WHERE id = ?")
            .bind(outcome)
            .bind(batch_id)
            .execute(&self.state.pool)
            .await?;
        Ok(())
    }

    /// Record a (re)send attempt whose outcome did not change the state
    /// (unclear), advancing the replay backoff bookkeeping.
    async fn note_send(&self, batch_id: i64, outcome: &str) -> Result<(), sqlx::Error> {
        let now = (self.state.now)();
        sqlx::query(
            "UPDATE batches SET send_attempts = send_attempts + 1, last_send_at = ?, \
             last_rpc_outcome = ? WHERE id = ?",
        )
        .bind(now)
        .bind(outcome)
        .bind(batch_id)
        .execute(&self.state.pool)
        .await?;
        Ok(())
    }

    /// Try to build one batch for `asset`. Returns true if a batch was created
    /// (and its send attempted). Insufficient inventory leaves claims queued.
    async fn build_batch(&self, asset: Asset, report: &mut TickReport) -> Result<bool, sqlx::Error> {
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
        let tx = build_mock_tx(asset.as_str(), claims, &inputs);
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
        // ever "sent". Every outcome is recorded as evidence on the batch.
        match self.node.send_transaction(&tx_hash, &tx_hex) {
            RpcOutcome::Accepted => {
                self.mark_broadcast(batch_id, OUTCOME_ACCEPTED, true).await?;
                report.batches_broadcast += 1;
                Ok(true)
            }
            RpcOutcome::Confirmed => {
                // A mock node may confirm instantly on send.
                self.mark_broadcast(batch_id, OUTCOME_ACCEPTED, true).await?;
                self.confirm_batch(batch_id).await?;
                report.batches_broadcast += 1;
                report.batches_confirmed += 1;
                Ok(true)
            }
            RpcOutcome::Rejected(reason) => {
                self.record_rejection(batch_id, &reason).await?;
                report.batches_rejected += 1;
                Ok(true)
            }
            // Unclear (timeout / unknown): keep tx_hash, membership and
            // occupancy; reconciliation replays the same persisted bytes
            // after the configured backoff, never a rebuilt tx.
            RpcOutcome::Unclear(reason) => {
                self.note_send(batch_id, &format!("send unclear: {reason}"))
                    .await?;
                Ok(true)
            }
            // A send must not report NotFound; keep the batch as-is.
            RpcOutcome::NotFound(reason) => {
                self.note_send(batch_id, &format!("send returned not-found: {reason}"))
                    .await?;
                Ok(true)
            }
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
