//! Integration tests for the local mock sender. Covers, per task:
//! both assets reaching confirmed end to end, multiple same-asset claims in
//! one batch, concurrent/duplicate ticks never double-picking claims or
//! inputs, insufficient inventory leaving claims queued, and an unclear mock
//! RPC keeping the original hash and occupancy.
//!
//! Recovery / broadcast-fault windows (architecture §6): a persisted batch
//! whose send was aborted before any known result, a node that accepted the
//! tx while the sender's response was lost, a batch marked `broadcast` whose
//! hash a brand-new mock node instance cannot find, and definite rejection /
//! input conflict staying terminal (never confirmed, never re-issued). Each
//! window closes and reopens the SQLite file and constructs a fresh sender to
//! simulate a restart, and asserts no second batch is created, the original
//! hash and transaction bytes are never rewritten, and no input is occupied
//! twice.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use faucet::address::LockScript;
use faucet::routes::router;
use faucet::sender::{
    seed_mock_inputs, LocalNode, MockNode, RpcOutcome, Sender, SenderConfig, MOCK_FEE_BASE,
};
use faucet::mock_engine::MockEngine;
use faucet::{connect, FaucetState, QuotaConfig, ServiceMode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const T0: i64 = 1_796_054_400; // 2026-12-01 16:00:00 UTC

fn temp_db(name: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "faucet-sender-{name}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    path.to_string_lossy().into_owned()
}

async fn test_state(db: &str) -> Arc<FaucetState> {
    let clock = Arc::new(AtomicI64::new(T0));
    Arc::new(FaucetState {
        pool: connect(db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode: ServiceMode::Mock,
        cwbtc_real: false,
    })
}

fn build_app(state: Arc<FaucetState>) -> axum::Router {
    router(state)
}

async fn post_claim(app: &axum::Router, ip: IpAddr, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/api/claims")
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::new(ip, 0)))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn get_claim(app: &axum::Router, id: i64) -> (StatusCode, Value) {
    let req = Request::builder()
        .uri(format!("/api/claims/{id}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn ckb_req(request_id: &str, address: &str, amount: i64) -> Value {
    json!({"asset": "ckb", "address": address, "amount": amount, "request_id": request_id})
}

fn cwbtc_req(request_id: &str, address: &str) -> Value {
    json!({"asset": "cwbtc", "address": address, "amount": 100, "request_id": request_id})
}

fn ip(i: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(192, 0, 2, i))
}

async fn sender_for(state: Arc<FaucetState>) -> Sender {
    // confirm_after = 0: the deterministic local node confirms on the next tick.
    let node = Arc::new(LocalNode::new(Duration::ZERO));
    Sender::new(
        state,
        node,
        Arc::new(MockEngine::new()),
        SenderConfig {
            max_recipients: 100,
            poll_interval: Duration::from_millis(50),
            confirm_after: Duration::ZERO,
            replay_base: Duration::from_secs(2),
            replay_max: Duration::from_secs(10),
        },
    )
}

async fn count(state: &FaucetState, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&state.pool).await.unwrap()
}

#[tokio::test]
async fn both_assets_end_to_end_confirmed() {
    let db = temp_db("e2e");
    let state = test_state(&db).await;
    seed_mock_inputs(&state, "e2e", 2, 2).await.unwrap();
    let app = build_app(state.clone());

    let addr_ckb = LockScript::short_address(&[0x11; 20]);
    let addr_cwbtc = LockScript::short_address(&[0x22; 20]);
    let (s1, b1) = post_claim(&app, ip(1), ckb_req("e-ckb", &addr_ckb, 10_000)).await;
    assert_eq!(s1, StatusCode::OK);
    // distinct IP: cWBTC has a per-IP 60s cooldown
    let (s2, b2) = post_claim(&app, ip(2), cwbtc_req("e-cwbtc", &addr_cwbtc)).await;
    assert_eq!(s2, StatusCode::OK);

    let sender = sender_for(state.clone()).await;
    let r1 = sender.tick().await.unwrap();
    assert_eq!(r1.batches_created, 2, "one batch per asset");

    // Accepted by the mock node immediately -> claims are broadcast.
    for id in [b1["id"].as_i64().unwrap(), b2["id"].as_i64().unwrap()] {
        let (_, body) = get_claim(&app, id).await;
        assert_eq!(body["status"], "broadcast");
        assert!(body["tx_hash"].is_string(), "batched claim exposes tx hash");
        assert!(body["batch_id"].is_i64());
        assert!(body["source_ip"].is_null(), "public API never exposes source_ip");
    }

    // Next tick confirms both batches.
    let r2 = sender.tick().await.unwrap();
    assert_eq!(r2.batches_confirmed, 2);
    let (_, g1) = get_claim(&app, b1["id"].as_i64().unwrap()).await;
    assert_eq!(g1["status"], "confirmed");
    assert_eq!(g1["batch_status"], "confirmed");

    // The stored mock tx is reviewable: sha256(tx_hex) == tx_hash.
    let (tx_hash, tx_hex): (String, Vec<u8>) =
        sqlx::query_as("SELECT tx_hash, tx_hex FROM batches WHERE id = ?")
            .bind(g1["batch_id"].as_i64().unwrap())
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(tx_hash, g1["tx_hash"], "GET returns the persisted batch hash");
    assert_eq!(
        format!("{:x}", Sha256::digest(&tx_hex)),
        tx_hash,
        "mock hash recomputes from the persisted bytes"
    );
    let tx_json: Value = serde_json::from_slice(&tx_hex).unwrap();
    assert_eq!(tx_json["asset"], "ckb");
    assert_eq!(tx_json["outputs"][0]["address"], addr_ckb);

    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn same_asset_claims_share_one_batch() {
    let db = temp_db("one-batch");
    let state = test_state(&db).await;
    seed_mock_inputs(&state, "one-batch", 4, 0).await.unwrap();
    let app = build_app(state.clone());

    let mut ids = Vec::new();
    for i in 0..3u8 {
        let addr = LockScript::short_address(&[0x30 + i; 20]);
        let (s, b) = post_claim(&app, ip(10 + i), ckb_req(&format!("ob-{i}"), &addr, 10_000)).await;
        assert_eq!(s, StatusCode::OK);
        ids.push(b["id"].as_i64().unwrap());
    }

    let sender = sender_for(state.clone()).await;
    let r = sender.tick().await.unwrap();
    assert_eq!(r.batches_created, 1);
    assert_eq!(count(&state, "SELECT COUNT(*) FROM batches").await, 1);
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM claims WHERE batch_id IS NOT NULL").await,
        3,
        "all three claims are batch members"
    );

    // Same tx hash for every member; one 500k input covers 30k + fee.
    let (tx_hash, member_cnt, inputs): (String, i64, i64) = sqlx::query_as(
        "SELECT b.tx_hash, (SELECT COUNT(*) FROM claims c WHERE c.batch_id = b.id), \
         (SELECT COUNT(*) FROM input_occupancies o WHERE o.batch_id = b.id) \
         FROM batches b",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(member_cnt, 3);
    assert_eq!(inputs, 1, "one mock input covers 3x10,000 + fee");
    for id in ids {
        let (_, body) = get_claim(&app, id).await;
        assert_eq!(body["tx_hash"], tx_hash, "same batch shares one hash");
    }
    let _ = MOCK_FEE_BASE;

    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn concurrent_ticks_never_double_pick() {
    let db = temp_db("race");
    let state = test_state(&db).await;
    seed_mock_inputs(&state, "race", 2, 0).await.unwrap();
    let app = build_app(state.clone());

    for i in 0..5u8 {
        let addr = LockScript::short_address(&[0x50 + i; 20]);
        let (s, _b) = post_claim(&app, ip(20 + i), ckb_req(&format!("rc-{i}"), &addr, 10_000)).await;
        assert_eq!(s, StatusCode::OK);
    }

    // Eight ticks racing for the same queued claims and inputs; then a
    // duplicate tick on top.
    let sender = Arc::new(sender_for(state.clone()).await);
    let mut handles = Vec::new();
    for _ in 0..8 {
        let s = sender.clone();
        handles.push(tokio::spawn(async move { s.tick().await }));
    }
    let mut created = 0;
    for h in handles {
        created += h.await.unwrap().unwrap().batches_created;
    }
    assert_eq!(created, 1, "concurrent ticks produce exactly one batch");
    let again = sender.tick().await.unwrap();
    assert_eq!(again.batches_created, 0, "duplicate tick finds nothing queued");

    // No claim in two batches; no input occupied twice.
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches").await, 1,
        "extra racing batches rolled back completely"
    );
    assert_eq!(
        count(
            &state,
            "SELECT COUNT(*) FROM claims WHERE status NOT IN ('broadcast','confirmed')"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &state,
            "SELECT COUNT(*) FROM (SELECT tx_hash, output_index FROM input_occupancies \
             GROUP BY tx_hash, output_index HAVING COUNT(*) > 1)"
        )
        .await,
        0,
        "no outpoint occupied twice"
    );
    assert_eq!(
        count(
            &state,
            "SELECT COUNT(*) FROM claims WHERE batch_id NOT IN (SELECT id FROM batches)"
        )
        .await,
        0,
        "no orphan membership"
    );

    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn insufficient_inventory_stays_queued() {
    let db = temp_db("inventory");
    let state = test_state(&db).await;
    // One cWBTC mock input = 1,000 cWBTC = 10 claims.
    seed_mock_inputs(&state, "inventory", 0, 1).await.unwrap();
    let app = build_app(state.clone());

    let mut last = None;
    for i in 0..11u8 {
        let addr = LockScript::short_address(&[0x70 + i; 20]);
        let (s, b) = post_claim(&app, ip(40 + i), cwbtc_req(&format!("iv-{i}"), &addr)).await;
        assert_eq!(s, StatusCode::OK, "claim {i}");
        last = Some(b["id"].as_i64().unwrap());
    }

    let sender = sender_for(state.clone()).await;
    let r = sender.tick().await.unwrap();
    assert_eq!(r.batches_created, 1);
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM claims WHERE status = 'broadcast'").await,
        10,
        "10 claims fit the single 1,000 cWBTC input"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM claims WHERE status = 'queued'").await,
        1,
        "the 11th stays queued: inventory exhausted"
    );

    // A duplicate tick must not retry, duplicate or drop it.
    let again = sender.tick().await.unwrap();
    assert_eq!(again.batches_created, 0);
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM claims WHERE status = 'queued'").await,
        1
    );
    let (_, body) = get_claim(&app, last.unwrap()).await;
    assert_eq!(body["status"], "queued");
    assert!(body["tx_hash"].is_null(), "unbatched claim has no tx hash");

    std::fs::remove_file(&db).ok();
}

/// Deterministic node whose send is always unclear (timeout / unknown), as is
/// its status query: the minimal-protection case from architecture §6.
struct UnclearNode;

impl MockNode for UnclearNode {
    fn send_transaction(&self, _tx_hash: &str, _tx_hex: &[u8]) -> RpcOutcome {
        RpcOutcome::Unclear("mock timeout".into())
    }
    fn tx_status(&self, _tx_hash: &str) -> RpcOutcome {
        RpcOutcome::Unclear("mock timeout".into())
    }
}

#[tokio::test]
async fn unclear_rpc_keeps_hash_and_occupancy() {
    let db = temp_db("unclear");
    let state = test_state(&db).await;
    seed_mock_inputs(&state, "unclear", 2, 0).await.unwrap();
    let app = build_app(state.clone());

    let addr = LockScript::short_address(&[0x90; 20]);
    let (s, b) = post_claim(&app, ip(60), ckb_req("uc-1", &addr, 10_000)).await;
    assert_eq!(s, StatusCode::OK);
    let claim_id = b["id"].as_i64().unwrap();

    let sender = Sender::new(
        state.clone(),
        Arc::new(UnclearNode),
        Arc::new(MockEngine::new()),
        SenderConfig {
            max_recipients: 100,
            poll_interval: Duration::from_millis(50),
            confirm_after: Duration::ZERO,
            replay_base: Duration::from_secs(2),
            replay_max: Duration::from_secs(10),
        },
    );
    let r1 = sender.tick().await.unwrap();
    assert_eq!(r1.batches_created, 1);
    assert_eq!(r1.batches_broadcast, 0, "unclear send is not a broadcast");
    let (_, body) = get_claim(&app, claim_id).await;
    assert_eq!(body["status"], "batched");
    let hash1 = body["tx_hash"].as_str().unwrap().to_string();

    // Next tick retries the SAME persisted bytes; still unclear -> unchanged.
    let r2 = sender.tick().await.unwrap();
    assert_eq!(r2.batches_broadcast, 0);
    let (_, body2) = get_claim(&app, claim_id).await;
    assert_eq!(body2["status"], "batched", "still not broadcast");
    assert_eq!(body2["tx_hash"], hash1, "original hash kept, never rebuilt");
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches").await,
        1,
        "no replacement batch"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM input_occupancies").await,
        1,
        "occupancy kept exactly once"
    );
    // The stored bytes are still the resend source.
    let (status, hex): (String, Vec<u8>) =
        sqlx::query_as("SELECT status, tx_hex FROM batches")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(status, "batched");
    assert!(!hex.is_empty());

    std::fs::remove_file(&db).ok();
}

// ---------------------------------------------------------------------------
// Restart / broadcast-fault recovery windows (architecture §6).
// ---------------------------------------------------------------------------

use std::collections::HashSet;
use std::sync::Mutex;

/// State-over-file SQLite: the same clock continues across the "restart".
async fn state_with_clock(db: &str, clock: Arc<AtomicI64>) -> Arc<FaucetState> {
    Arc::new(FaucetState {
        pool: connect(db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode: ServiceMode::Mock,
        cwbtc_real: false,
    })
}

fn recovery_sender(state: Arc<FaucetState>, node: Arc<dyn MockNode>) -> Sender {
    Sender::new(
        state,
        node,
        Arc::new(MockEngine::new()),
        SenderConfig {
            max_recipients: 100,
            poll_interval: Duration::from_millis(50),
            confirm_after: Duration::ZERO,
            replay_base: Duration::from_secs(30),
            replay_max: Duration::from_secs(300),
        },
    )
}

/// Deterministic scriptable mock node with send tracking for assertions.
struct CountingNode {
    inner: Mutex<Counting>,
    /// send() stores the tx but reports Unclear ("response lost").
    send_reports_unclear: bool,
    /// send() reports this definite rejection instead of accepting.
    reject_reason: Option<String>,
    /// tx_status reports Confirmed (not merely Accepted) for known hashes.
    auto_confirm: AtomicBool,
    /// What tx_status returns for a hash the node does not hold: NotFound
    /// ("definitely unknown", the default) or Unclear ("status timeout").
    unknown_status: Mutex<RpcOutcome>,
}

struct Counting {
    sent: Vec<(String, Vec<u8>)>,
    accepted: HashSet<String>,
}

impl CountingNode {
    fn accepting() -> Self {
        Self {
            inner: Mutex::new(Counting {
                sent: Vec::new(),
                accepted: HashSet::new(),
            }),
            send_reports_unclear: false,
            reject_reason: None,
            auto_confirm: AtomicBool::new(true),
            unknown_status: Mutex::new(RpcOutcome::NotFound("unknown tx".into())),
        }
    }

    fn send_count(&self) -> usize {
        self.inner.lock().unwrap().sent.len()
    }

    fn sent_bytes(&self) -> Vec<(String, Vec<u8>)> {
        self.inner.lock().unwrap().sent.clone()
    }

    /// Let tx_status start confirming known hashes (mimics confirm_after=0).
    fn enable_confirm(&self) {
        self.auto_confirm.store(true, Ordering::SeqCst);
    }

    /// Script what a status query returns for hashes the node never accepted.
    fn set_unknown_status(&self, outcome: RpcOutcome) {
        *self.unknown_status.lock().unwrap() = outcome;
    }
}

impl MockNode for CountingNode {
    fn send_transaction(&self, tx_hash: &str, tx_hex: &[u8]) -> RpcOutcome {
        let mut c = self.inner.lock().unwrap();
        c.sent.push((tx_hash.to_string(), tx_hex.to_vec()));
        if let Some(reason) = &self.reject_reason {
            return RpcOutcome::Rejected(reason.clone());
        }
        // The node stores the tx even when the response is "lost", exactly
        // like a real node that accepted bytes the sender never heard back.
        c.accepted.insert(tx_hash.to_string());
        if self.send_reports_unclear {
            RpcOutcome::Unclear("mock response lost".into())
        } else {
            RpcOutcome::Accepted
        }
    }

    fn tx_status(&self, tx_hash: &str) -> RpcOutcome {
        let c = self.inner.lock().unwrap();
        if !c.accepted.contains(tx_hash) {
            // Scriptable per fixture: a definite NotFound, or a status timeout
            // / temporary outage (Unclear).
            return self.unknown_status.lock().unwrap().clone();
        }
        if self.auto_confirm.load(Ordering::SeqCst) {
            RpcOutcome::Confirmed
        } else {
            RpcOutcome::Accepted
        }
    }
}

/// Capture the persisted batch state for cross-restart equality assertions.
async fn batch_snapshot(state: &FaucetState, batch_id: i64) -> (String, Vec<u8>, String) {
    sqlx::query_as("SELECT tx_hash, tx_hex, status FROM batches WHERE id = ?")
        .bind(batch_id)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn reopen(state: Arc<FaucetState>) {
    state.pool.close().await;
}

async fn occupancy_unchanged(state: &FaucetState, batch_id: i64, want: i64) {
    assert_eq!(
        count(
            state,
            "SELECT COUNT(*) FROM (SELECT tx_hash, output_index FROM input_occupancies \
             GROUP BY tx_hash, output_index HAVING COUNT(*) > 1)"
        )
        .await,
        0,
        "no outpoint occupied twice"
    );
    assert_eq!(
        count(
            state,
            &format!("SELECT COUNT(*) FROM input_occupancies WHERE batch_id = {batch_id}")
        )
        .await,
        want,
        "occupancy kept exactly, not doubled"
    );
}

/// Window 1: batch persisted, then the process died before any known send
/// result. After a restart the recovery loop must NOT resubmit on the first
/// short poll (backoff), then replay the SAME persisted bytes, converge to
/// confirmed, and never create a second batch or double the occupancy.
#[tokio::test]
async fn restart_recovers_unsent_batch_via_spaced_replay() {
    let db = temp_db("recover-unsent");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = state_with_clock(&db, clock.clone()).await;
    seed_mock_inputs(&state, "recover-unsent", 2, 0).await.unwrap();
    let app = build_app(state.clone());

    let addr = LockScript::short_address(&[0xa1; 20]);
    let (s, b) = post_claim(&app, ip(70), ckb_req("ru-1", &addr, 10_000)).await;
    assert_eq!(s, StatusCode::OK);
    let claim_id = b["id"].as_i64().unwrap();

    // First sender: every RPC result unclear (send attempted, outcome lost).
    let sender = recovery_sender(state.clone(), Arc::new(UnclearNode));
    let r1 = sender.tick().await.unwrap();
    assert_eq!(r1.batches_created, 1);
    assert_eq!(r1.batches_broadcast, 0);
    let (hash0, hex0, status0) = batch_snapshot(&state, 1).await;
    assert_eq!(status0, "batched");

    // --- restart: close the pool, reopen the same file, new sender, healthy node
    drop(sender);
    drop(app);
    reopen(state).await;
    let node = Arc::new(CountingNode::accepting());
    node.enable_confirm();
    let state2 = state_with_clock(&db, clock.clone()).await;
    let app2 = build_app(state2.clone());
    let sender2 = recovery_sender(state2.clone(), node.clone());

    // Short poll right after restart: still inside the backoff, so the node
    // must NOT see a resubmit; state, hash and occupancy are untouched.
    let r2 = sender2.tick().await.unwrap();
    assert_eq!(r2.replays, 0, "no replay during backoff");
    assert_eq!(node.send_count(), 0, "no short-poll resubmit");
    let (hash1, hex1, status1) = batch_snapshot(&state2, 1).await;
    assert_eq!(hash1, hash0);
    assert_eq!(hex1, hex0);
    assert_eq!(status1, status0);
    occupancy_unchanged(&state2, 1, 1).await;

    // Advance past the base backoff: the same persisted bytes are replayed.
    clock.store(T0 + 30, Ordering::SeqCst);
    let r3 = sender2.tick().await.unwrap();
    assert_eq!(r3.replays, 1);
    assert_eq!(node.send_count(), 1);
    assert_eq!(
        node.sent_bytes()[0],
        (hash0.clone(), hex0.clone()),
        "replayed bytes are the persisted bytes, bit for bit"
    );
    let (hash2, hex2, status2) = batch_snapshot(&state2, 1).await;
    assert_eq!(status2, "broadcast");
    assert_eq!(hash2, hash0, "hash never rewritten");
    assert_eq!(hex2, hex0, "bytes never rewritten");

    // Confirmable: the next tick converges the whole batch.
    let r4 = sender2.tick().await.unwrap();
    assert_eq!(r4.batches_confirmed, 1);
    let (_, body) = get_claim(&app2, claim_id).await;
    assert_eq!(body["status"], "confirmed");
    assert_eq!(body["batch_status"], "confirmed");
    assert_eq!(body["tx_hash"], hash0, "confirmed under the original hash");

    // Exactly one batch ever, no doubled occupancy.
    assert_eq!(count(&state2, "SELECT COUNT(*) FROM batches").await, 1);
    occupancy_unchanged(&state2, 1, 1).await;

    drop(sender2);
    drop(app2);
    drop(state2);
    std::fs::remove_file(&db).ok();
}

/// Window 2: the node accepted the transaction but the send response was
/// lost, and the app died before recording anything. On restart the recovery
/// loop must adopt `broadcast` from the hash query alone — WITHOUT resending
/// — and then converge to confirmed. Total sends across both processes: one.
#[tokio::test]
async fn node_accepted_but_response_lost_recovers_without_resend() {
    let db = temp_db("recover-lost");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = state_with_clock(&db, clock.clone()).await;
    seed_mock_inputs(&state, "recover-lost", 2, 0).await.unwrap();
    let app = build_app(state.clone());

    let addr = LockScript::short_address(&[0xa2; 20]);
    let (s, b) = post_claim(&app, ip(71), ckb_req("rl-1", &addr, 10_000)).await;
    assert_eq!(s, StatusCode::OK);
    let claim_id = b["id"].as_i64().unwrap();

    // The node stores the tx on send but the response never reaches us.
    let node = Arc::new(CountingNode {
        send_reports_unclear: true,
        auto_confirm: AtomicBool::new(false),
        ..CountingNode::accepting()
    });
    let sender = recovery_sender(state.clone(), node.clone());
    let r1 = sender.tick().await.unwrap();
    assert_eq!(r1.batches_created, 1);
    assert_eq!(r1.batches_broadcast, 0, "response was lost");
    let (hash0, hex0, status0) = batch_snapshot(&state, 1).await;
    assert_eq!(status0, "batched", "app never learned of the acceptance");

    // --- restart (app only; the node keeps its memory of the accepted tx)
    drop(sender);
    drop(app);
    reopen(state).await;
    let state2 = state_with_clock(&db, clock.clone()).await;
    let app2 = build_app(state2.clone());
    let sender2 = recovery_sender(state2.clone(), node.clone());

    // Query-first recovery: tx_status proves the node has the hash, so the
    // batch is adopted as broadcast with NO additional send.
    let r2 = sender2.tick().await.unwrap();
    assert_eq!(r2.batches_broadcast, 1);
    assert_eq!(
        node.send_count(),
        1,
        "exactly one send ever: recovery queried instead of resubmitting"
    );
    let (hash1, hex1, status1) = batch_snapshot(&state2, 1).await;
    assert_eq!(status1, "broadcast");
    assert_eq!(hash1, hash0, "original hash kept");
    assert_eq!(hex1, hex0, "original bytes kept");

    // Then the node confirms; the batch converges.
    node.enable_confirm();
    let r3 = sender2.tick().await.unwrap();
    assert_eq!(r3.batches_confirmed, 1);
    let (_, body) = get_claim(&app2, claim_id).await;
    assert_eq!(body["status"], "confirmed");
    assert_eq!(body["tx_hash"], hash0);
    assert_eq!(node.send_count(), 1, "still no resend");

    assert_eq!(count(&state2, "SELECT COUNT(*) FROM batches").await, 1);
    occupancy_unchanged(&state2, 1, 1).await;

    drop(sender2);
    drop(app2);
    drop(state2);
    std::fs::remove_file(&db).ok();
}

/// Window 3: the app marked the batch `broadcast`, then BOTH the app and the
/// (mock) node restarted — a brand-new node instance has never seen the hash.
/// The batch must keep its original state and hash, not be regrouped, and be
/// reconciled by replaying the SAME persisted bytes once the backoff elapses.
#[tokio::test]
async fn broadcast_lost_across_new_node_instance_replays_same_bytes() {
    let db = temp_db("recover-newnode");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = state_with_clock(&db, clock.clone()).await;
    seed_mock_inputs(&state, "recover-newnode", 2, 0).await.unwrap();
    let app = build_app(state.clone());

    let addr = LockScript::short_address(&[0xa3; 20]);
    let (s, b) = post_claim(&app, ip(72), ckb_req("nn-1", &addr, 10_000)).await;
    assert_eq!(s, StatusCode::OK);
    let claim_id = b["id"].as_i64().unwrap();

    // First process: normal broadcast against node A.
    let node_a = Arc::new(CountingNode::accepting());
    let sender = recovery_sender(state.clone(), node_a.clone());
    let r1 = sender.tick().await.unwrap();
    assert_eq!(r1.batches_broadcast, 1);
    let (hash0, hex0, status0) = batch_snapshot(&state, 1).await;
    assert_eq!(status0, "broadcast");

    // --- restart everything, including a brand-new mock node instance
    drop(sender);
    drop(app);
    reopen(state).await;
    let node_b = Arc::new(CountingNode::accepting());
    node_b.enable_confirm();
    let state2 = state_with_clock(&db, clock.clone()).await;
    let app2 = build_app(state2.clone());
    let sender2 = recovery_sender(state2.clone(), node_b.clone());

    // The new node cannot find the hash: keep tracking the broadcast batch,
    // change nothing, and do not resubmit during the backoff.
    let r2 = sender2.tick().await.unwrap();
    assert_eq!(r2.replays, 0);
    assert_eq!(r2.batches_confirmed, 0, "unknown hash is not a confirmation");
    assert_eq!(node_b.send_count(), 0);
    let (hash1, hex1, status1) = batch_snapshot(&state2, 1).await;
    assert_eq!(status1, "broadcast", "kept tracking, original state kept");
    assert_eq!(hash1, hash0, "original hash kept");
    assert_eq!(hex1, hex0, "original bytes kept");
    occupancy_unchanged(&state2, 1, 1).await;

    // After the backoff the same bytes reconcile the new node; then it
    // confirms: the scenario converges without a second batch.
    clock.store(T0 + 30, Ordering::SeqCst);
    let r3 = sender2.tick().await.unwrap();
    assert_eq!(r3.replays, 1);
    assert_eq!(node_b.send_count(), 1);
    assert_eq!(
        node_b.sent_bytes()[0],
        (hash0.clone(), hex0.clone()),
        "new node instance receives the original persisted bytes"
    );
    let r4 = sender2.tick().await.unwrap();
    assert_eq!(r4.batches_confirmed, 1);
    let (_, body) = get_claim(&app2, claim_id).await;
    assert_eq!(body["status"], "confirmed");
    assert_eq!(body["tx_hash"], hash0);

    assert_eq!(count(&state2, "SELECT COUNT(*) FROM batches").await, 1);
    occupancy_unchanged(&state2, 1, 1).await;

    drop(sender2);
    drop(app2);
    drop(state2);
    std::fs::remove_file(&db).ok();
}

/// Regression: a status TIMEOUT must never trigger a replay, even long past
/// the backoff — the sender records it and keeps the original state, hash and
/// occupancy while it keeps polling. Only when the node then reports the hash
/// as definitively NOT FOUND does the spaced replay of the original bytes
/// happen. (Before the NotFound/Unclear split, both cases replayed.)
#[tokio::test]
async fn status_timeout_never_replays_then_notfound_replays() {
    let db = temp_db("recover-timeout");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = state_with_clock(&db, clock.clone()).await;
    seed_mock_inputs(&state, "recover-timeout", 2, 0).await.unwrap();
    let app = build_app(state.clone());

    let addr = LockScript::short_address(&[0xa5; 20]);
    let (s, b) = post_claim(&app, ip(74), ckb_req("to-1", &addr, 10_000)).await;
    assert_eq!(s, StatusCode::OK);
    let claim_id = b["id"].as_i64().unwrap();

    // First process: normal broadcast against node A.
    let node_a = Arc::new(CountingNode::accepting());
    let sender = recovery_sender(state.clone(), node_a.clone());
    let r1 = sender.tick().await.unwrap();
    assert_eq!(r1.batches_broadcast, 1);
    let (hash0, hex0, status0) = batch_snapshot(&state, 1).await;
    assert_eq!(status0, "broadcast");

    // --- restart; node B's STATUS endpoint is down (every query times out)
    drop(sender);
    drop(app);
    reopen(state).await;
    let node_b = Arc::new(CountingNode::accepting());
    node_b.enable_confirm();
    node_b.set_unknown_status(RpcOutcome::Unclear("mock status timeout".into()));
    let state2 = state_with_clock(&db, clock.clone()).await;
    let app2 = build_app(state2.clone());
    let sender2 = recovery_sender(state2.clone(), node_b.clone());

    // Far past the backoff, but the status query keeps timing out: keep the
    // original state/hash/occupancy, record the outcome, send NOTHING.
    for round in 0..3 {
        clock.store(T0 + 3600 * (round + 1), Ordering::SeqCst);
        let r = sender2.tick().await.unwrap();
        assert_eq!(r.replays, 0, "timeout must not replay (round {round})");
        assert_eq!(
            node_b.send_count(),
            0,
            "send counter stays put while status times out (round {round})"
        );
        let (hash1, hex1, status1) = batch_snapshot(&state2, 1).await;
        assert_eq!(status1, "broadcast", "round {round}: state kept");
        assert_eq!(hash1, hash0, "round {round}: hash kept");
        assert_eq!(hex1, hex0, "round {round}: bytes kept");
        occupancy_unchanged(&state2, 1, 1).await;
        let evidence: String =
            sqlx::query_scalar("SELECT last_rpc_outcome FROM batches WHERE id = 1")
                .fetch_one(&state2.pool)
                .await
                .unwrap();
        assert!(
            evidence.contains("status timeout"),
            "round {round}: timeout recorded as evidence"
        );
        let (_, body) = get_claim(&app2, claim_id).await;
        assert_eq!(body["status"], "broadcast", "round {round}: claim unchanged");
    }

    // The node recovers and now answers the SAME query with a definite
    // NOT FOUND: only now does the backoff-eligible replay of the original
    // persisted bytes happen, and it converges.
    node_b.set_unknown_status(RpcOutcome::NotFound("unknown tx".into()));
    let r2 = sender2.tick().await.unwrap();
    assert_eq!(r2.replays, 1, "not-found grounds the replay");
    assert_eq!(node_b.send_count(), 1);
    assert_eq!(
        node_b.sent_bytes()[0],
        (hash0.clone(), hex0.clone()),
        "replay sends the original persisted bytes, bit for bit"
    );
    let r3 = sender2.tick().await.unwrap();
    assert_eq!(r3.batches_confirmed, 1);
    let (_, body2) = get_claim(&app2, claim_id).await;
    assert_eq!(body2["status"], "confirmed");
    assert_eq!(body2["tx_hash"], hash0);
    assert_eq!(count(&state2, "SELECT COUNT(*) FROM batches").await, 1);
    occupancy_unchanged(&state2, 1, 1).await;

    drop(sender2);
    drop(app2);
    drop(state2);
    std::fs::remove_file(&db).ok();
}

/// Rejection windows: a definite rejection or an input conflict reported by
/// the node is terminal. The batch and its members are never mistaken for
/// confirmed, the claims are never regrouped into a new batch (even against a
/// later healthy node with the backoff long elapsed), and the original hash,
/// bytes, occupancy and the rejection reason are preserved for review.
#[tokio::test]
async fn definite_rejection_and_input_conflict_are_terminal() {
    let cases = [
        ("reject-ckb", "ckb", "input conflict: mock outpoint (0xdead, 0) already spent", "conflict"),
        ("reject-cwbtc", "cwbtc", "definitely rejected: malformed mock witness", "rejected"),
    ];
    for (name, asset, reason, substr) in cases {
        let db = temp_db(name);
        let clock = Arc::new(AtomicI64::new(T0));
        let state = state_with_clock(&db, clock.clone()).await;
        seed_mock_inputs(&state, name, 2, 2).await.unwrap();
        let app = build_app(state.clone());

        let addr = LockScript::short_address(&[0xa4; 20]);
        let body = if asset == "ckb" {
            ckb_req("rj-1", &addr, 10_000)
        } else {
            cwbtc_req("rj-1", &addr)
        };
        let (s, b) = post_claim(&app, ip(73), body).await;
        assert_eq!(s, StatusCode::OK, "{name}: intake");
        let claim_id = b["id"].as_i64().unwrap();

        // First tick: the node rejects the send (here: an input conflict).
        let rejecting = Arc::new(CountingNode {
            reject_reason: Some(reason.to_string()),
            ..CountingNode::accepting()
        });
        let sender = recovery_sender(state.clone(), rejecting.clone());
        let r1 = sender.tick().await.unwrap();
        assert_eq!(r1.batches_rejected, 1, "{name}: rejection recorded");
        let (hash0, hex0, status0) = batch_snapshot(&state, 1).await;
        assert_eq!(status0, "batched", "{name}: stored status kept as evidence");
        let rejected_at: Option<i64> =
            sqlx::query_scalar("SELECT rejected_at FROM batches WHERE id = 1")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert!(rejected_at.is_some(), "{name}: terminal marker set");
        let kept: String =
            sqlx::query_scalar("SELECT rejection_reason FROM batches WHERE id = 1")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        // The original rejection reason is preserved verbatim at the head,
        // followed by the hash re-check evidence that authorized going
        // terminal (rejection classification re-queries before terminal).
        assert!(kept.starts_with(reason), "{name}: reason preserved: {kept}");
        assert!(
            kept.contains("re-check"),
            "{name}: terminal rejection records the re-check evidence: {kept}"
        );

        // --- restart against a HEALTHY node, backoff long elapsed
        drop(sender);
        drop(app);
        reopen(state).await;
        let healthy = Arc::new(CountingNode::accepting());
        healthy.enable_confirm();
        let state2 = state_with_clock(&db, clock.clone()).await;
        let app2 = build_app(state2.clone());
        let sender2 = recovery_sender(state2.clone(), healthy.clone());
        clock.store(T0 + 10_000, Ordering::SeqCst);
        for _ in 0..3 {
            sender2.tick().await.unwrap();
        }

        // Never confirmed, never re-issued, never regrouped.
        assert_eq!(healthy.send_count(), 0, "{name}: rejected batch is skipped entirely");
        assert_eq!(
            count(&state2, "SELECT COUNT(*) FROM batches").await,
            1,
            "{name}: no second batch"
        );
        let (hash1, hex1, _) = batch_snapshot(&state2, 1).await;
        assert_eq!(hash1, hash0, "{name}: hash untouched");
        assert_eq!(hex1, hex0, "{name}: bytes untouched");
        occupancy_unchanged(&state2, 1, 1).await;
        assert_eq!(
            count(&state2, "SELECT COUNT(*) FROM claims WHERE status = 'failed'").await,
            1,
            "{name}: claim terminal, not re-queued"
        );
        assert_eq!(
            count(&state2, "SELECT COUNT(*) FROM claims WHERE status IN ('batched','broadcast','confirmed')").await,
            0,
            "{name}: never mistreated as confirmed"
        );

        // Public API shows an explainable failure with the preserved reason.
        let (_, body2) = get_claim(&app2, claim_id).await;
        assert_eq!(body2["status"], "failed");
        assert_eq!(body2["batch_status"], "rejected");
        assert!(
            body2["rejection_reason"]
                .as_str()
                .unwrap()
                .contains(substr),
            "{name}: reason visible via API"
        );

        drop(sender2);
        drop(app2);
        drop(state2);
        std::fs::remove_file(&db).ok();
    }
}

// ---------------------------------------------------------------------------
// Fault isolation and bounded concurrent reconciliation
// ---------------------------------------------------------------------------

struct CkbFailingEngine {
    inner: MockEngine,
    fail_ckb: AtomicBool,
}

impl faucet::engine::TxEngine for CkbFailingEngine {
    fn supports(&self, asset: faucet::Asset) -> bool {
        faucet::engine::TxEngine::supports(&self.inner, asset)
    }

    fn build_tx<'a>(
        &'a self,
        state: &'a FaucetState,
        claims: &'a [faucet::ClaimRow],
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Option<faucet::engine::BuiltTx>, faucet::engine::EngineError>>
                + Send
                + 'a,
        >,
    > {
        if self.fail_ckb.load(Ordering::SeqCst)
            && claims.first().map(|c| c.asset.as_str()) == Some("ckb")
        {
            Box::pin(async {
                Err(faucet::engine::EngineError::Message(
                    "injected CKB build failure".into(),
                ))
            })
        } else {
            faucet::engine::TxEngine::build_tx(&self.inner, state, claims)
        }
    }
}

#[tokio::test]
async fn ckb_build_error_does_not_block_cwbtc_batch_in_same_tick() {
    let db = temp_db("asset-isolation");
    let state = test_state(&db).await;
    seed_mock_inputs(&state, "asset-isolation", 4, 4).await.unwrap();
    let app = build_app(state.clone());

    let (s1, b1) = post_claim(
        &app,
        ip(11),
        ckb_req("iso-ckb", &LockScript::short_address(&[0x61; 20]), 10_000),
    )
    .await;
    assert_eq!(s1, StatusCode::OK);
    let (s2, b2) = post_claim(
        &app,
        ip(12),
        cwbtc_req("iso-cwbtc", &LockScript::short_address(&[0x62; 20])),
    )
    .await;
    assert_eq!(s2, StatusCode::OK);

    let engine = Arc::new(CkbFailingEngine {
        inner: MockEngine::new(),
        fail_ckb: AtomicBool::new(true),
    });
    let sender = Sender::new(
        state.clone(),
        Arc::new(LocalNode::new(Duration::ZERO)),
        engine.clone(),
        SenderConfig {
            max_recipients: 100,
            poll_interval: Duration::from_millis(50),
            confirm_after: Duration::ZERO,
            replay_base: Duration::from_secs(2),
            replay_max: Duration::from_secs(10),
        },
    );

    // Tick 1: CKB build fails, cWBTC must still build and broadcast in the same tick.
    let r1 = sender.tick().await.unwrap();
    assert_eq!(r1.batches_created, 1, "cWBTC batch built despite CKB failure");
    let ckb_id = b1["id"].as_i64().unwrap();
    let cwbtc_id = b2["id"].as_i64().unwrap();
    let (_, ckb_body) = get_claim(&app, ckb_id).await;
    let (_, cwbtc_body) = get_claim(&app, cwbtc_id).await;
    assert_eq!(ckb_body["status"], "queued", "failed CKB stays queued, not failed");
    assert_eq!(cwbtc_body["status"], "broadcast", "cWBTC was batched and broadcast");

    // Tick 2: once CKB recovers it is also batched and broadcast.
    engine.fail_ckb.store(false, Ordering::SeqCst);
    let r2 = sender.tick().await.unwrap();
    assert_eq!(r2.batches_created, 1, "recovered CKB batches on next tick");
    let (_, ckb_body2) = get_claim(&app, ckb_id).await;
    assert_eq!(ckb_body2["status"], "broadcast");

    drop(sender);
    state.pool.close().await;
    std::fs::remove_file(&db).ok();
    for suffix in ["-wal", "-shm"] {
        std::fs::remove_file(format!("{db}{suffix}")).ok();
    }
}

struct SlowStatusNode {
    in_flight: std::sync::atomic::AtomicUsize,
    max_seen: std::sync::atomic::AtomicUsize,
}

impl MockNode for SlowStatusNode {
    fn send_transaction(&self, _tx_hash: &str, _tx_hex: &[u8]) -> RpcOutcome {
        RpcOutcome::Accepted
    }

    fn tx_status(&self, _tx_hash: &str) -> RpcOutcome {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_seen.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        RpcOutcome::Accepted
    }
}

#[tokio::test]
async fn reconcile_status_lookups_run_concurrently_with_bound() {
    let db = temp_db("reconcile-concurrency");
    let state = test_state(&db).await;
    // 10 in-flight broadcast batches for reconcile to check by hash.
    for i in 0..10u8 {
        sqlx::query(
            "INSERT INTO batches (asset, tx_hash, tx_hex, status, created_at) \
             VALUES ('ckb', ?, x'00', 'broadcast', 1)",
        )
        .bind(format!("0x{}", format!("{:02}", i).repeat(32)))
        .execute(&state.pool)
        .await
        .unwrap();
    }

    let node = Arc::new(SlowStatusNode {
        in_flight: std::sync::atomic::AtomicUsize::new(0),
        max_seen: std::sync::atomic::AtomicUsize::new(0),
    });
    let sender = Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(MockEngine::new()),
        SenderConfig {
            max_recipients: 100,
            poll_interval: Duration::from_millis(50),
            confirm_after: Duration::ZERO,
            replay_base: Duration::from_secs(2),
            replay_max: Duration::from_secs(10),
        },
    );

    let r = sender.tick().await.unwrap();
    assert_eq!(r.batches_created, 0, "no queued claims to build");
    let max_seen = node.max_seen.load(Ordering::SeqCst);
    assert!(
        (2..=5).contains(&max_seen),
        "status lookups should run concurrently but bounded at 5, observed max_in_flight={max_seen}"
    );

    drop(sender);
    state.pool.close().await;
    for suffix in ["", "-wal", "-shm"] {
        std::fs::remove_file(format!("{db}{suffix}")).ok();
    }
}

// ---------------------------------------------------------------------------
// Concurrent transition guards and non-overlapping run loop
// ---------------------------------------------------------------------------

struct StaleRejectNode {
    calls: std::sync::atomic::AtomicUsize,
    started_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release_rx: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl MockNode for StaleRejectNode {
    fn send_transaction(&self, _tx_hash: &str, _tx_hex: &[u8]) -> RpcOutcome {
        RpcOutcome::Accepted
    }

    fn tx_status(&self, _tx_hash: &str) -> RpcOutcome {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            // Tick B's initial status lookup (started first, answered late):
            // signal leader that B is blocked, then wait until A confirmed.
            if let Some(tx) = self.started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            self.release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .expect("timed out waiting for test to release stale rejection");
            return RpcOutcome::Rejected("stale backend pool rejection".into());
        }
        if n == 1 {
            // Tick A's status lookup (runs while B is blocked): confirms.
            return RpcOutcome::Confirmed;
        }
        // B's classify_rejection hash re-check: definitively not found.
        RpcOutcome::NotFound("stale node view has no such tx".into())
    }
}

#[tokio::test]
async fn stale_rejection_after_confirm_cannot_mark_confirmed_batch_rejected() {
    let db = temp_db("rejection-race");
    let state = test_state(&db).await;
    let app = build_app(state.clone());

    // Seed one claim then put it into a broadcast batch directly so it is in-flight.
    let (s, body) = post_claim(
        &app,
        ip(21),
        ckb_req("race-claim", &LockScript::short_address(&[0x71; 20]), 10_000),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let claim_id = body["id"].as_i64().unwrap();

    let batch_id: i64 = sqlx::query(
        "INSERT INTO batches (asset, tx_hash, tx_hex, status, created_at, broadcast_at) \
         VALUES ('ckb', ?, x'00', 'broadcast', 1, 1)",
    )
    .bind(format!("0x{}", "ab".repeat(32)))
    .execute(&state.pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query("UPDATE claims SET status = 'broadcast', batch_id = ? WHERE id = ?")
        .bind(batch_id)
        .bind(claim_id)
        .execute(&state.pool)
        .await
        .unwrap();

    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let node = Arc::new(StaleRejectNode {
        calls: std::sync::atomic::AtomicUsize::new(0),
        started_tx: std::sync::Mutex::new(Some(started_tx)),
        release_rx: std::sync::Mutex::new(release_rx),
    });
    let cfg = || SenderConfig {
        max_recipients: 100,
        poll_interval: Duration::from_millis(50),
        confirm_after: Duration::ZERO,
        replay_base: Duration::from_secs(2),
        replay_max: Duration::from_secs(10),
    };
    let sender_a = Arc::new(Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(MockEngine::new()),
        cfg(),
    ));
    let sender_b = Arc::new(Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(MockEngine::new()),
        cfg(),
    ));

    // B starts first and blocks inside its first tx_status (holds stale view).
    let b_task = tokio::spawn({
        let b = sender_b.clone();
        async move { b.tick().await }
    });
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("B status lookup did not start within 5s")
        .expect("started channel dropped");

    // A runs and confirms the batch while B is still holding its stale result.
    let ra = sender_a.tick().await.unwrap();
    assert_eq!(ra.batches_confirmed, 1, "A confirmed the batch");

    // Now release B to deliver its stale Rejected -> recheck NotFound sequence.
    release_tx.send(()).unwrap();
    let rb = tokio::time::timeout(Duration::from_secs(5), b_task)
        .await
        .expect("B tick timed out")
        .unwrap()
        .unwrap();
    assert_eq!(rb.batches_rejected, 0, "stale rejection must not count as a newly rejected batch");

    let (b_status, rejected_at): (String, Option<i64>) =
        sqlx::query_as("SELECT status, rejected_at FROM batches WHERE id = ?")
            .bind(batch_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(b_status, "confirmed");
    assert!(rejected_at.is_none(), "confirmed batch must never gain rejected_at from stale tick");

    // Public API status stays self-consistent (confirmed / confirmed, no rejection_reason).
    let (code, claim_body) = get_claim(&app, claim_id).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(claim_body["status"], "confirmed");
    assert_eq!(claim_body["batch_status"], "confirmed");
    assert!(claim_body["rejection_reason"].is_null());

    drop((sender_a, sender_b, app));
    state.pool.close().await;
    for suffix in ["", "-wal", "-shm"] {
        std::fs::remove_file(format!("{db}{suffix}")).ok();
    }
}

struct OverlapProbeNode {
    in_flight: std::sync::atomic::AtomicUsize,
    max_in_flight: std::sync::atomic::AtomicUsize,
    calls: std::sync::atomic::AtomicUsize,
}

impl MockNode for OverlapProbeNode {
    fn send_transaction(&self, _tx_hash: &str, _tx_hex: &[u8]) -> RpcOutcome {
        RpcOutcome::Accepted
    }

    fn tx_status(&self, _tx_hash: &str) -> RpcOutcome {
        let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(cur, Ordering::SeqCst);
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        RpcOutcome::Accepted
    }
}

#[tokio::test]
async fn run_loop_never_overlaps_slow_ticks() {
    let db = temp_db("no-overlap-run");
    let state = test_state(&db).await;
    sqlx::query(
        "INSERT INTO batches (asset, tx_hash, tx_hex, status, created_at) \
         VALUES ('ckb', ?, x'00', 'broadcast', 1)",
    )
    .bind(format!("0x{}", "cd".repeat(32)))
    .execute(&state.pool)
    .await
    .unwrap();

    let node = Arc::new(OverlapProbeNode {
        in_flight: std::sync::atomic::AtomicUsize::new(0),
        max_in_flight: std::sync::atomic::AtomicUsize::new(0),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let sender = Arc::new(Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(MockEngine::new()),
        SenderConfig {
            max_recipients: 100,
            // Poll much faster than the 60ms status lookup so any overlap bug
            // (or timeout-cancelled tick overlapping) would fire immediately.
            poll_interval: Duration::from_millis(5),
            confirm_after: Duration::ZERO,
            replay_base: Duration::from_secs(2),
            replay_max: Duration::from_secs(10),
        },
    ));

    let handle = tokio::spawn(sender.run());
    tokio::time::sleep(Duration::from_millis(500)).await;
    handle.abort();
    let _ = handle.await;

    assert!(node.calls.load(Ordering::SeqCst) >= 3, "loop ran multiple ticks");
    assert_eq!(
        node.max_in_flight.load(Ordering::SeqCst),
        1,
        "sender run loop must never overlap ticks even when poll interval < RPC latency"
    );

    state.pool.close().await;
    for suffix in ["", "-wal", "-shm"] {
        std::fs::remove_file(format!("{db}{suffix}")).ok();
    }
}
