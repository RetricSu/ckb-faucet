//! Batch sender state machine (docs/architecture.md §5/§6): batches queued
//! claims per asset through a pluggable `TxEngine`, persists tx, membership
//! and input occupancy BEFORE calling the node adapter (the call runs
//! outside the write transaction), then drives claims through
//! `queued -> batched -> broadcast -> confirmed`.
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
//! Engines (`engine::TxEngine`) own asset-specific transaction construction
//! and signing — the deterministic local mock (`mock_engine`, sha256 over
//! canonical mock JSON, reviewable) or the real Pudge CKB adapter (`pudge`,
//! ckb-sdk signed molecule bytes). The node adapter (`MockNode`) is a thin
//! side-effect-free mapping from node RPC results to `RpcOutcome`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use tracing::{debug, error, info, warn};
#[cfg(feature = "local-mock")]
use std::time::Instant;
use std::time::Duration;

use crate::engine::{BuiltTx, EngineError, TxEngine};
use crate::{Asset, FaucetState, WriteTx};

#[derive(Debug)]
pub enum SenderError {
    Sqlx(sqlx::Error),
    Engine(EngineError),
}

impl fmt::Display for SenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SenderError::Sqlx(e) => write!(f, "{e}"),
            SenderError::Engine(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SenderError {}

impl From<sqlx::Error> for SenderError {
    fn from(e: sqlx::Error) -> Self {
        SenderError::Sqlx(e)
    }
}

impl From<EngineError> for SenderError {
    fn from(e: EngineError) -> Self {
        SenderError::Engine(e)
    }
}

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
    /// status: tx reached the node's confirmation threshold.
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

/// Node adapter. Implementations must be side-effect-free apart from their
/// own bookkeeping: the sender persists everything before calling in.
/// `send_transaction` never returns `NotFound` (that is a status-only result).
///
/// Implementations: `LocalNode` (deterministic built-in mock),
/// `pudge::PudgeNode` (real Pudge JSON-RPC). Node I/O happens inside
/// `spawn_blocking` so blocking RPC clients never stall the async executor.
pub trait MockNode: Send + Sync {
    fn send_transaction(&self, tx_hash: &str, tx_hex: &[u8]) -> RpcOutcome;
    /// Query by hash. `Unclear` means timeout / temporarily unavailable;
    /// `NotFound` means the node definitively has no such transaction.
    fn tx_status(&self, tx_hash: &str) -> RpcOutcome;
}

/// The built-in deterministic local node (local-mock feature only): every
/// send is accepted; a tx confirms exactly `confirm_after` after acceptance.
#[cfg(feature = "local-mock")]
pub struct LocalNode {
    confirm_after: Duration,
    accepted: Mutex<std::collections::HashMap<String, Instant>>,
}

#[cfg(feature = "local-mock")]
impl LocalNode {
    pub fn new(confirm_after: Duration) -> Self {
        Self {
            confirm_after,
            accepted: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

#[cfg(feature = "local-mock")]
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

// Re-exports so existing local-mock entry points and tests keep their import paths.
#[cfg(feature = "local-mock")]
pub use crate::mock_engine::{
    build_mock_tx, hex_encode, mock_tx_hash, seed_mock_inputs, MockInput, MockOutPoint,
    MockOutput, MockTx, CKB_INPUT_CAPACITY, CWBTC_INPUT_AMOUNT, MOCK_FEE_BASE,
};

#[derive(Debug, sqlx::FromRow)]
struct PendingBatch {
    id: i64,
    asset: String,
    status: String,
    tx_hash: String,
    tx_hex: Vec<u8>,
    send_attempts: i64,
    last_send_at: Option<i64>,
}

/// Minimum interval (seconds) between repeated insufficient-funds warnings for
/// the same asset so an empty hot wallet or waiting-for-change window does not
/// spam logs every poll tick.
const SHORTAGE_WARN_INTERVAL_SECS: i64 = 600;

/// Replay cap: a batch whose node definitively reports NOT FOUND is only
/// re-broadcast up to this many attempts (growing backoff between them).
/// Past the cap the sender PAUSES re-broadcasting — state, the original
/// hash and input occupancy all stay untouched, the batch keeps being
/// classified by hash on every tick (Confirmed/Accepted/Unclear still
/// handled normally), and the pause is recorded as evidence for manual
/// review. Nothing is ever failed based on the attempt count alone
/// (Manager review).
const MAX_REPLAY_ATTEMPTS: i64 = 50;

/// Max concurrent `get_transaction` status queries during one reconcile pass.
/// Bounds RPC fan-out while avoiding serial per-batch latency pile-ups.
const RECONCILE_RPC_CONCURRENCY: usize = 5;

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
    /// Rejections whose hash re-check was unclear: state, hash and
    /// occupancy kept for manual review (no state change).
    pub rejections_deferred: usize,
}

/// Runs one sender tick against the database. Safe to call concurrently and
/// to call in a retry loop: every mutation happens in a short
/// `BEGIN IMMEDIATE` write transaction, with the claim-status guard and the
/// outpoint PRIMARY KEY as the final defences against double-picking.
pub struct Sender {
    pub state: Arc<FaucetState>,
    pub node: Arc<dyn MockNode>,
    pub engine: Arc<dyn TxEngine>,
    pub cfg: SenderConfig,
    last_shortage_warn: Mutex<HashMap<&'static str, i64>>,
    paused_batches_warned: Mutex<HashSet<i64>>,
}

impl Sender {
    pub fn new(
        state: Arc<FaucetState>,
        node: Arc<dyn MockNode>,
        engine: Arc<dyn TxEngine>,
        cfg: SenderConfig,
    ) -> Self {
        Self {
            state,
            node,
            engine,
            cfg,
            last_shortage_warn: Mutex::new(HashMap::new()),
            paused_batches_warned: Mutex::new(HashSet::new()),
        }
    }

    fn should_warn_shortage(&self, asset: Asset) -> bool {
        let now = (self.state.now)();
        let mut map = self.last_shortage_warn.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(asset.as_str()).copied() {
            Some(last) if now.saturating_sub(last) < SHORTAGE_WARN_INTERVAL_SECS => false,
            _ => {
                map.insert(asset.as_str(), now);
                true
            }
        }
    }

    fn clear_shortage_warn(&self, asset: Asset) {
        self.last_shortage_warn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(asset.as_str());
    }

    fn mark_paused_batch_warned(&self, batch_id: i64) -> bool {
        self.paused_batches_warned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(batch_id)
    }

    pub async fn tick(&self) -> Result<TickReport, SenderError> {
        let mut report = TickReport::default();
        self.reconcile(&mut report).await?;
        // Build one new batch per asset, oldest queued claims first. Claims of
        // a rejected batch are 'failed', never 'queued', so they cannot be
        // regrouped into a second transaction. An error building one asset's
        // batch must NOT skip the other asset's batch in this tick.
        for asset in [Asset::Ckb, Asset::Cwbtc] {
            if !self.engine.supports(asset) {
                // e.g. real Pudge CKB mode never touches cWBTC claims.
                continue;
            }
            match self.build_batch(asset, &mut report).await {
                Ok(true) => report.batches_created += 1,
                Ok(false) => {}
                Err(e) => {
                    error!(asset = asset.as_str(), error = %e, "faucet sender build_batch failed; continuing with other assets");
                }
            }
        }
        Ok(report)
    }

    /// Recovery for every persisted batch still in flight (`batched` or
    /// `broadcast`, not terminally rejected), architecture §6: query the node
    /// for the persisted hash FIRST and act on what is verifiable.
    async fn reconcile(&self, report: &mut TickReport) -> Result<(), SenderError> {
        // Reads outside the write transaction (architecture §4); the original
        // tx_hash and tx_hex are the only things ever (re)sent.
        let pending: Vec<PendingBatch> = sqlx::query_as(
            "SELECT id, asset, status, tx_hash, tx_hex, send_attempts, last_send_at FROM batches \
             WHERE status IN ('batched','broadcast') AND rejected_at IS NULL ORDER BY id",
        )
        .fetch_all(&self.state.pool)
        .await?;
        // Issue bounded batches of concurrent read-only status lookups so a
        // backlog of in-flight batches does not serialize into N * RTT seconds.
        // State transitions are still applied sequentially below in id order.
        for chunk in pending.chunks(RECONCILE_RPC_CONCURRENCY) {
            let mut handles = Vec::with_capacity(chunk.len());
            for b in chunk {
                handles.push(tokio::spawn(rpc_status(
                    self.node.clone(),
                    b.tx_hash.clone(),
                )));
            }
            for (b, handle) in chunk.iter().zip(handles) {
                let outcome = match handle.await {
                    Ok(outcome) => outcome,
                    Err(e) => RpcOutcome::Unclear(format!("status lookup task failed: {e}")),
                };
                self.apply_status_outcome(b, outcome, report).await?;
            }
        }
        Ok(())
    }

    async fn apply_status_outcome(
        &self,
        b: &PendingBatch,
        outcome: RpcOutcome,
        report: &mut TickReport,
    ) -> Result<(), SenderError> {
        match outcome {
            RpcOutcome::Confirmed => {
                // Applies to both 'batched' (the node accepted the tx even
                // though our send result was lost) and 'broadcast'.
                self.confirm_batch(b.id).await?;
                report.batches_confirmed += 1;
                info!(
                    batch_id = b.id,
                    asset = %b.asset,
                    tx_hash = %b.tx_hash,
                    "batch confirmed"
                );
            }
            RpcOutcome::Accepted => {
                if b.status == "batched" {
                    // The node has the tx; adopt broadcast WITHOUT resending.
                    self.mark_broadcast(b.id, "node already accepted; adopted on recovery", false)
                        .await?;
                    report.batches_broadcast += 1;
                    info!(
                        batch_id = b.id,
                        asset = %b.asset,
                        tx_hash = %b.tx_hash,
                        "batch adopted as broadcast on recovery"
                    );
                } else {
                    // Already tracked as broadcast: just keep polling.
                    self.note_outcome(b.id, "accepted by node; still tracking").await?;
                }
            }
            RpcOutcome::Rejected(reason) => {
                self.classify_rejection(b, &reason, report).await?;
            }
            RpcOutcome::NotFound(why) => {
                // The one signal that permits replaying the persisted
                // bytes — and only after the backoff, so a short poll
                // never resubmits. Past the replay cap, pause
                // re-broadcasting (state, hash and occupancy untouched,
                // classification by hash continues) and record the pause
                // as evidence for manual review.
                if self.due_for_replay(b.send_attempts, b.last_send_at) {
                    if b.send_attempts >= MAX_REPLAY_ATTEMPTS {
                        self.note_outcome(
                            b.id,
                            &format!(
                                "not found: {why}; replay cap {MAX_REPLAY_ATTEMPTS} reached, \
                                 re-broadcast paused; state, hash and occupancy kept \
                                 for manual review"
                            ),
                        )
                        .await?;
                        if self.mark_paused_batch_warned(b.id) {
                            warn!(
                                batch_id = b.id,
                                asset = %b.asset,
                                tx_hash = %b.tx_hash,
                                send_attempts = b.send_attempts,
                                reason = %why,
                                "batch replay cap reached; paused for manual review"
                            );
                        } else {
                            debug!(
                                batch_id = b.id,
                                asset = %b.asset,
                                tx_hash = %b.tx_hash,
                                send_attempts = b.send_attempts,
                                reason = %why,
                                "batch remains paused at replay cap"
                            );
                        }
                    } else {
                        report.replays += 1;
                        self.replay(b, &format!("not found: {why}"), report)
                            .await?;
                    }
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
                warn!(
                    batch_id = b.id,
                    asset = %b.asset,
                    tx_hash = %b.tx_hash,
                    reason = %reason,
                    "batch status check unclear"
                );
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
    ) -> Result<(), SenderError> {
        match rpc_send(&self.node, &b.tx_hash, &b.tx_hex).await {
            RpcOutcome::Accepted => {
                if b.status == "batched" {
                    self.mark_broadcast(b.id, &format!("{why}; replay accepted"), true)
                        .await?;
                } else {
                    // Already 'broadcast': the replay only reconciles the node.
                    self.note_send(b.id, &format!("{why}; replay accepted")).await?;
                }
                report.batches_broadcast += 1;
                info!(
                    batch_id = b.id,
                    asset = %b.asset,
                    tx_hash = %b.tx_hash,
                    send_attempts = b.send_attempts + 1,
                    "batch replay accepted"
                );
            }
            RpcOutcome::Confirmed => {
                // A mock node may confirm instantly on resend.
                self.note_send(b.id, &format!("{why}; replay confirmed")).await?;
                self.confirm_batch(b.id).await?;
                report.batches_confirmed += 1;
                info!(
                    batch_id = b.id,
                    asset = %b.asset,
                    tx_hash = %b.tx_hash,
                    "batch replay confirmed"
                );
            }
            RpcOutcome::Rejected(reason) => {
                self.classify_rejection(b, &reason, report).await?;
            }
            RpcOutcome::Unclear(reason) => {
                self.note_send(b.id, &format!("{why}; replay unclear: {reason}"))
                    .await?;
                warn!(
                    batch_id = b.id,
                    asset = %b.asset,
                    tx_hash = %b.tx_hash,
                    reason = %reason,
                    "batch replay outcome unclear"
                );
            }
            // A send must not report NotFound; treat it like an unclear result.
            RpcOutcome::NotFound(reason) => {
                self.note_send(b.id, &format!("{why}; replay returned not-found: {reason}"))
                    .await?;
                warn!(
                    batch_id = b.id,
                    asset = %b.asset,
                    tx_hash = %b.tx_hash,
                    reason = %reason,
                    "batch replay returned not-found"
                );
            }
        }
        Ok(())
    }

    /// A definite rejection must never make an already-landed (or still
    /// pending) transaction look failed. An input-conflict / `Dead`
    /// rejection is exactly what replaying an ALREADY-COMMITTED tx looks
    /// like to the node. Re-query by the persisted hash and act on what is
    /// verifiable (review findings F1 + Manager review):
    ///   Confirmed          -> advance the whole batch;
    ///   Accepted (pool)    -> adopt `broadcast` / keep tracking;
    ///   Unclear (timeout)  -> keep state, hash and occupancy, note the
    ///                         rejected-but-unverified outcome for review;
    ///   NotFound (definite)-> only now go terminal with the reason kept.
    /// The original hash, bytes and occupancy are never touched.
    async fn classify_rejection(
        &self,
        b: &PendingBatch,
        reason: &str,
        report: &mut TickReport,
    ) -> Result<(), SenderError> {
        match rpc_status(self.node.clone(), b.tx_hash.clone()).await {
            RpcOutcome::Confirmed => {
                self.confirm_batch(b.id).await?;
                report.batches_confirmed += 1;
                info!(
                    batch_id = b.id,
                    asset = %b.asset,
                    tx_hash = %b.tx_hash,
                    reason = %reason,
                    "batch rejected on send but confirmed on re-check"
                );
            }
            RpcOutcome::Accepted => {
                if b.status == "batched" {
                    self.mark_broadcast(
                        b.id,
                        "rejected by node but re-check shows the tx in pool; adopted broadcast",
                        false,
                    )
                    .await?;
                    report.batches_broadcast += 1;
                } else {
                    self.note_outcome(
                        b.id,
                        "rejected by node but re-check shows the tx in pool; still tracking",
                    )
                    .await?;
                }
                info!(
                    batch_id = b.id,
                    asset = %b.asset,
                    tx_hash = %b.tx_hash,
                    reason = %reason,
                    "batch rejected on send but present in pool on re-check"
                );
            }
            RpcOutcome::Unclear(why) => {
                // Advance the replay backoff bookkeeping (note_send bumps
                // send_attempts/last_send_at) so a node that alternates
                // unclear/not-found across queries cannot drive an unspaced
                // reject-replay cycle (review finding F-A). After a bounded
                // number of unverified rejections, park the batch as
                // terminal-for-review instead of retrying forever.
                self.note_send(
                    b.id,
                    &format!(
                        "rejected by node ({reason}) but re-check unclear: {why}; \
                         keeping state, hash and occupancy for manual review"
                    ),
                )
                .await?;
                report.rejections_deferred += 1;
                warn!(
                    batch_id = b.id,
                    asset = %b.asset,
                    tx_hash = %b.tx_hash,
                    reason = %reason,
                    recheck = %why,
                    "faucet sender: batch rejected but hash re-check is unclear; kept for manual review"
                );
            }
            RpcOutcome::NotFound(why) => {
                let applied = self
                    .record_rejection(b.id, &format!("{reason}; re-check not found: {why}"))
                    .await?;
                if applied {
                    report.batches_rejected += 1;
                    error!(
                        batch_id = b.id,
                        asset = %b.asset,
                        tx_hash = %b.tx_hash,
                        reason = %reason,
                        recheck = %why,
                        "batch terminally rejected"
                    );
                } else {
                    info!(
                        batch_id = b.id,
                        asset = %b.asset,
                        tx_hash = %b.tx_hash,
                        "batch rejection superseded by concurrent state change; left untouched"
                    );
                }
            }
            // The status query itself reports the tx rejected: both signals
            // agree, so this is a definite rejection.
            RpcOutcome::Rejected(status_reason) => {
                let applied = self
                    .record_rejection(b.id, &format!("{reason}; re-check: {status_reason}"))
                    .await?;
                if applied {
                    report.batches_rejected += 1;
                    error!(
                        batch_id = b.id,
                        asset = %b.asset,
                        tx_hash = %b.tx_hash,
                        reason = %reason,
                        recheck = %status_reason,
                        "batch terminally rejected"
                    );
                } else {
                    info!(
                        batch_id = b.id,
                        asset = %b.asset,
                        tx_hash = %b.tx_hash,
                        "batch rejection superseded by concurrent state change; left untouched"
                    );
                }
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
        // Run ticks strictly sequentially and never overlap a slow tick with
        // the next one. Skip missed intervals rather than bursting retries.
        // Deliberately NO timeout-cancellation around tick(): dropping an
        // in-flight rpc_send future does not stop its detached spawn_blocking
        // work, which can still broadcast to the node while send_attempts/
        // last_send_at bookkeeping would be skipped. Per-RPC hard timeouts and
        // consecutive-failure circuit breakers bound slow ticks instead.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(e) = self.tick().await {
                error!(error = %e, "faucet sender tick error");
            }
        }
    }

    /// A persisted batch reached the node's confirmation threshold: advance
    /// the whole batch and its members. Works from both 'batched' (send
    /// result lost but the node accepted) and 'broadcast'.
    async fn confirm_batch(&self, batch_id: i64) -> Result<(), SenderError> {
        let now = (self.state.now)();
        let mut tx = WriteTx::begin(&self.state.pool).await?;
        let result = async {
            sqlx::query(
                "UPDATE batches SET status = 'confirmed', confirmed_at = ?, \
                 last_rpc_outcome = 'confirmed by node' \
                 WHERE id = ? AND status IN ('batched','broadcast') AND rejected_at IS NULL",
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
        finish_tx(tx, result).await?;
        Ok(())
    }

    /// Adopt the broadcast state. `sent` additionally records a (re)send
    /// attempt (evidence + replay spacing bookkeeping).
    async fn mark_broadcast(
        &self,
        batch_id: i64,
        evidence: &str,
        sent: bool,
    ) -> Result<(), SenderError> {
        let now = (self.state.now)();
        let mut tx = WriteTx::begin(&self.state.pool).await?;
        let result = async {
            let changed = if sent {
                sqlx::query(
                    "UPDATE batches SET status = 'broadcast', broadcast_at = COALESCE(broadcast_at, ?), \
                     send_attempts = send_attempts + 1, last_send_at = ?, last_rpc_outcome = ? \
                     WHERE id = ? AND status = 'batched' AND rejected_at IS NULL",
                )
                .bind(now)
                .bind(now)
                .bind(evidence)
                .bind(batch_id)
                .execute(&mut *tx)
                .await?
                .rows_affected()
            } else {
                sqlx::query(
                    "UPDATE batches SET status = 'broadcast', broadcast_at = COALESCE(broadcast_at, ?), \
                     last_rpc_outcome = ? WHERE id = ? AND status = 'batched' AND rejected_at IS NULL",
                )
                .bind(now)
                .bind(evidence)
                .bind(batch_id)
                .execute(&mut *tx)
                .await?
                .rows_affected()
            };
            if changed > 0 {
                sqlx::query(
                    "UPDATE claims SET status = 'broadcast' WHERE batch_id = ? AND status = 'batched'",
                )
                .bind(batch_id)
                .execute(&mut *tx)
                .await?;
            }
            Ok::<_, sqlx::Error>(())
        }
        .await;
        finish_tx(tx, result).await?;
        Ok(())
    }

    /// Definite rejection or input conflict: terminal for the recovery loop
    /// (rejected_at IS NOT NULL excludes the batch forever), with the reason
    /// kept as evidence. Only transitions batches still in ('batched','broadcast')
    /// (never overwrites a concurrently confirmed batch); returns true iff
    /// this call actually applied the rejection.
    async fn record_rejection(&self, batch_id: i64, reason: &str) -> Result<bool, SenderError> {
        let now = (self.state.now)();
        let mut tx = WriteTx::begin(&self.state.pool).await?;
        let result = async {
            let updated = sqlx::query(
                "UPDATE batches SET rejected_at = ?, rejection_reason = ?, last_rpc_outcome = ? \
                 WHERE id = ? AND status IN ('batched','broadcast') AND rejected_at IS NULL",
            )
            .bind(now)
            .bind(reason)
            .bind(format!("rejected: {reason}"))
            .bind(batch_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if updated == 0 {
                return Ok(false);
            }
            sqlx::query(
                "UPDATE claims SET status = 'failed' \
                 WHERE batch_id = ? AND status IN ('batched','broadcast')",
            )
            .bind(batch_id)
            .execute(&mut *tx)
            .await?;
            Ok::<_, sqlx::Error>(true)
        }
        .await;
        match result {
            Ok(true) => {
                tx.commit().await?;
                Ok(true)
            }
            Ok(false) => {
                tx.rollback().await?;
                Ok(false)
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e.into())
            }
        }
    }

    /// Record the observed RPC outcome as evidence without touching state.
    /// Guarded to in-flight batches so a late/stale lookup cannot overwrite
    /// terminal evidence such as 'confirmed by node'.
    async fn note_outcome(&self, batch_id: i64, outcome: &str) -> Result<(), SenderError> {
        sqlx::query(
            "UPDATE batches SET last_rpc_outcome = ? \
             WHERE id = ? AND status IN ('batched','broadcast') AND rejected_at IS NULL",
        )
        .bind(outcome)
        .bind(batch_id)
        .execute(&self.state.pool)
        .await?;
        Ok(())
    }

    /// Record a (re)send attempt whose outcome did not change the state
    /// (unclear), advancing the replay backoff bookkeeping (in-flight only).
    async fn note_send(&self, batch_id: i64, outcome: &str) -> Result<(), SenderError> {
        let now = (self.state.now)();
        sqlx::query(
            "UPDATE batches SET send_attempts = send_attempts + 1, last_send_at = ?, \
             last_rpc_outcome = ? WHERE id = ? AND status IN ('batched','broadcast') AND rejected_at IS NULL",
        )
        .bind(now)
        .bind(outcome)
        .bind(batch_id)
        .execute(&self.state.pool)
        .await?;
        Ok(())
    }

    /// Try to build one batch for `asset`. Returns true if a batch was created
    /// (and its send attempted). Engines signal insufficient funds by
    /// returning `Ok(None)`, which leaves claims queued.
    async fn build_batch(&self, asset: Asset, report: &mut TickReport) -> Result<bool, SenderError> {
        // Reads outside the write transaction (architecture §4: only local
        // validation and short writes hold the SQLite write lock).
        let claims = self.oldest_queued(asset).await?;
        if claims.is_empty() {
            return Ok(false);
        }
        let Some(built) = self.engine.build_tx(&self.state, &claims).await? else {
            if self.should_warn_shortage(asset) {
                warn!(
                    asset = asset.as_str(),
                    queued_claims = claims.len(),
                    "skipping batch: insufficient funds or no spendable inputs"
                );
            } else {
                debug!(
                    asset = asset.as_str(),
                    queued_claims = claims.len(),
                    "skipping batch: insufficient funds or no spendable inputs"
                );
            }
            return Ok(false); // engine cannot fund them now: keep queued
        };
        self.clear_shortage_warn(asset);

        // Short write transaction: create the batch, atomically claim the
        // queued rows, occupy the inputs. Any race (concurrent tick took the
        // claims, or an input) aborts the whole batch — nothing partial.
        let batch_id = match self.persist_batch(asset, &built).await {
            Ok(id) => id,
            Err(BatchError::Race) => return Ok(false), // someone else got them first
            Err(BatchError::Sqlx(e)) => return Err(e.into()),
        };

        // Node RPC OUTSIDE the write transaction (architecture §4/§6):
        // persistence already happened, so only the already-stored bytes are
        // ever "sent". Every outcome is recorded as evidence on the batch.
        match rpc_send(&self.node, &built.tx_hash, &built.tx_hex).await {
            RpcOutcome::Accepted => {
                self.mark_broadcast(batch_id, OUTCOME_ACCEPTED, true).await?;
                report.batches_broadcast += 1;
                info!(
                    batch_id,
                    asset = asset.as_str(),
                    tx_hash = %built.tx_hash,
                    claims = built.claim_ids.len(),
                    "batch broadcast accepted"
                );
                Ok(true)
            }
            RpcOutcome::Confirmed => {
                // A mock node may confirm instantly on send.
                self.mark_broadcast(batch_id, OUTCOME_ACCEPTED, true).await?;
                self.confirm_batch(batch_id).await?;
                report.batches_broadcast += 1;
                report.batches_confirmed += 1;
                info!(
                    batch_id,
                    asset = asset.as_str(),
                    tx_hash = %built.tx_hash,
                    claims = built.claim_ids.len(),
                    "batch broadcast and confirmed"
                );
                Ok(true)
            }
            RpcOutcome::Rejected(reason) => {
                // Re-check by the persisted hash before anything terminal:
                // an already-landed tx (or a racy pool rejection) must not
                // mark paid claims failed (classify_rejection).
                let pending = PendingBatch {
                    id: batch_id,
                    asset: asset.as_str().to_string(),
                    status: "batched".to_string(),
                    tx_hash: built.tx_hash.clone(),
                    tx_hex: built.tx_hex.clone(),
                    send_attempts: 0,
                    last_send_at: None,
                };
                self.classify_rejection(&pending, &reason, report).await?;
                Ok(true)
            }
            // Unclear (timeout / unknown): keep tx_hash, membership and
            // occupancy; reconciliation replays the same persisted bytes
            // after the configured backoff, never a rebuilt tx.
            RpcOutcome::Unclear(reason) => {
                self.note_send(batch_id, &format!("send unclear: {reason}"))
                    .await?;
                warn!(
                    batch_id,
                    asset = asset.as_str(),
                    tx_hash = %built.tx_hash,
                    reason = %reason,
                    "batch broadcast outcome unclear"
                );
                Ok(true)
            }
            // A send must not report NotFound; keep the batch as-is.
            RpcOutcome::NotFound(reason) => {
                self.note_send(batch_id, &format!("send returned not-found: {reason}"))
                    .await?;
                warn!(
                    batch_id,
                    asset = asset.as_str(),
                    tx_hash = %built.tx_hash,
                    reason = %reason,
                    "batch broadcast returned not-found"
                );
                Ok(true)
            }
        }
    }

    async fn oldest_queued(&self, asset: Asset) -> Result<Vec<crate::ClaimRow>, SenderError> {
        Ok(sqlx::query_as(
            "SELECT id, asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, \
             amount_base, source_ip, status, created_at, batch_id \
             FROM claims WHERE status = 'queued' AND asset = ? ORDER BY id LIMIT ?",
        )
        .bind(asset.as_str())
        .bind(self.cfg.max_recipients as i64)
        .fetch_all(&self.state.pool)
        .await?)
    }

    async fn persist_batch(
        &self,
        asset: Asset,
        built: &BuiltTx,
    ) -> Result<i64, BatchError> {
        let now = (self.state.now)();
        let mut tx = WriteTx::begin(&self.state.pool)
            .await
            .map_err(BatchError::Sqlx)?;
        let result = async {
            let batch_id: i64 = sqlx::query(
                "INSERT INTO batches (asset, tx_hash, tx_hex, status, created_at) \
                 VALUES (?, ?, ?, 'batched', ?)",
            )
            .bind(asset.as_str())
            .bind(&built.tx_hash)
            .bind(&built.tx_hex)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .last_insert_rowid();

            // Atomic pick: exactly the rows still queued become this batch's
            // members. A concurrent tick that got there first makes this
            // update touch fewer rows -> whole batch aborts.
            let mut marks = 0u64;
            for &claim_id in &built.claim_ids {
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
            if marks != built.claim_ids.len() as u64 {
                return Err(BatchError::Race);
            }

            // Occupy every input; the outpoint PRIMARY KEY backstops this even
            // if two ticks somehow picked the same input.
            for input in &built.inputs {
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

/// Node `send_transaction` on a blocking thread, so real RPC adapters do not
/// stall the async executor. A join failure is "unclear" (timeout semantics:
/// the node may have received bytes we never heard back about).
async fn rpc_send(node: &Arc<dyn MockNode>, tx_hash: &str, tx_hex: &[u8]) -> RpcOutcome {
    let node = node.clone();
    let tx_hash = tx_hash.to_string();
    let tx_hex = tx_hex.to_vec();
    match tokio::task::spawn_blocking(move || node.send_transaction(&tx_hash, &tx_hex)).await {
        Ok(outcome) => outcome,
        Err(e) => RpcOutcome::Unclear(format!("rpc task failed to complete: {e}")),
    }
}

/// Node `tx_status` on a blocking thread (see `rpc_send`). Takes owned
/// handles so callers may also run lookups concurrently via `tokio::spawn`.
async fn rpc_status(node: Arc<dyn MockNode>, tx_hash: String) -> RpcOutcome {
    match tokio::task::spawn_blocking(move || node.tx_status(&tx_hash)).await {
        Ok(outcome) => outcome,
        Err(e) => RpcOutcome::Unclear(format!("rpc task failed to complete: {e}")),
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
    tx: WriteTx,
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
