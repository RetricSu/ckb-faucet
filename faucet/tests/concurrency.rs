//! Concurrency and multi-instance boundary tests (docs/architecture.md §4–§6).
//!
//! Scope: offline only (temporary local SQLite files + in-process Axum
//! routers + deterministic mock node adapters; no real chain, wallet or
//! funds). Verifies the supported topology (same-host intake instances +
//! one sender sharing ONE SQLite database) and probes the isolated dual-
//! sender boundary: unique `request_id` dedup, per-IP quota serialization,
//! atomic batch/input occupancy, and replay of persisted bytes only.

#[cfg(feature = "local-mock")]
use std::collections::HashSet;
#[cfg(feature = "local-mock")]
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
#[cfg(feature = "local-mock")]
use std::sync::Mutex;
#[cfg(feature = "local-mock")]
use std::sync::Arc;
#[cfg(feature = "local-mock")]
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use faucet::address::LockScript;
use faucet::routes::router;
#[cfg(feature = "local-mock")]
use faucet::sender::{
    hex_encode, seed_mock_inputs, LocalNode, MockNode, RpcOutcome, Sender, SenderConfig,
};
#[cfg(feature = "local-mock")]
use faucet::mock_engine::MockEngine;
use faucet::{FaucetState, QuotaConfig};
use serde_json::{json, Value};
use tower::ServiceExt;

fn temp_db(name: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "faucet-concurrency-{name}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    path.to_string_lossy().into_owned()
}

fn cleanup_db(db: &str) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{db}{suffix}"));
    }
}

fn ip(i: u32) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(
        192,
        0,
        2,
        (i % 250 + 1) as u8,
    ))
}

fn ckb_req(request_id: &str, address: &str, amount: i64) -> Value {
    json!({"asset": "ckb", "address": address, "amount": amount, "request_id": request_id})
}

/// Distinct 20-byte lock args per (namespace, index) so per-address monthly
/// quotas never collide across test phases.
fn unique_addr(tag: u8, index: u32) -> String {
    let mut args = [0u8; 20];
    args[0] = tag;
    args[4..8].copy_from_slice(&index.to_be_bytes());
    LockScript::short_address(&args)
}

async fn post_claim(app: &axum::Router, peer: IpAddr, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/api/claims")
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::new(peer, 0)))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// Two intake instances (independent SQLite pools) sharing one SQLite file:
/// concurrent duplicate `request_id` retries across both instances must
/// insert exactly one row and consume quota once; concurrent same-IP bursts
/// must stop at the exact per-IP quota; 200 distinct-IP claims across both
/// instances must all be accepted with zero internal (`SQLITE_BUSY`) errors.
#[tokio::test]
async fn dual_intake_shared_sqlite_dedup_and_quota() {
    let db = temp_db("dual-intake");
    let state_a = FaucetState::new(&db, QuotaConfig::default()).await.unwrap();
    let state_b = FaucetState::new(&db, QuotaConfig::default()).await.unwrap();
    let app_a = router(state_a.clone());
    let app_b = router(state_b.clone());

    // A. 100 concurrent retries of one request_id across both instances.
    let addr = LockScript::short_address(&[0x11; 20]);
    let mut handles = Vec::new();
    for i in 0..100u32 {
        let app = if i % 2 == 0 { app_a.clone() } else { app_b.clone() };
        let body = ckb_req("shared-req-1", &addr, 10_000);
        // Dedicated RFC 5737 TEST-NET-2 IP so whichever racing retry wins
        // never pre-consumes the 192.0.2.8 IP used by the quota phase below.
        let peer = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
        handles.push(tokio::spawn(async move { post_claim(&app, peer, body).await }));
    }
    let mut ids = Vec::new();
    let mut fresh = 0;
    let mut deduped = 0;
    for h in handles {
        let (status, body) = h.await.unwrap();
        assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
        ids.push(body["id"].as_i64().unwrap());
        if body["deduped"].as_bool().unwrap() {
            deduped += 1;
        } else {
            fresh += 1;
        }
    }
    assert_eq!(fresh, 1, "exactly one non-deduplicated insert");
    assert_eq!(deduped, 99, "all racing retries deduplicated");
    assert!(ids.iter().all(|&id| id == ids[0]), "all retries return the original claim id");

    // B. Conflicting reuse of the same request_id is a 409, never a second row.
    let (status, body) = post_claim(&app_b, ip(200), ckb_req("shared-req-1", &addr, 100_000)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "request_conflict");

    // C1. 40 concurrent same-address + same-IP CKB 10,000 claims -> 30 accepted (300,000 monthly cap) + 10 HTTP 429.
    let mut handles = Vec::new();
    for i in 0..40u32 {
        let app = if i % 2 == 0 { app_a.clone() } else { app_b.clone() };
        let body = ckb_req(&format!("addr-burst-{i}"), &LockScript::short_address(&[0x21; 20]), 10_000);
        handles.push(tokio::spawn(async move { post_claim(&app, ip(6), body).await }));
    }
    let (mut addr_ok, mut addr_limited) = (0, 0);
    for h in handles {
        let (status, body) = h.await.unwrap();
        match status {
            StatusCode::OK => addr_ok += 1,
            StatusCode::TOO_MANY_REQUESTS => addr_limited += 1,
            _ => panic!("unexpected status {status}: {body}"),
        }
    }
    assert_eq!((addr_ok, addr_limited), (30, 10), "per-address monthly quota serialized across two pools");

    // C2. 120 concurrent distinct-address + same-IP CKB 10,000 claims -> 60 accepted (600,000 CKB cap) + 60 HTTP 429.
    let mut handles = Vec::new();
    for i in 0..120u32 {
        let app = if i % 2 == 0 { app_a.clone() } else { app_b.clone() };
        let addr = unique_addr(0x40, i);
        let body = ckb_req(&format!("ip-burst-{i}"), &addr, 10_000);
        handles.push(tokio::spawn(async move { post_claim(&app, ip(7), body).await }));
    }
    let (mut ok, mut limited) = (0, 0);
    for h in handles {
        let (status, body) = h.await.unwrap();
        match status {
            StatusCode::OK => ok += 1,
            StatusCode::TOO_MANY_REQUESTS => limited += 1,
            _ => panic!("unexpected status {status}: {body}"),
        }
    }
    assert_eq!((ok, limited), (60, 60), "single-IP quota serialized across two pools");

    // D. 200 concurrent distinct-IP claims across both intake pools.
    let mut handles = Vec::new();
    for i in 0..200u32 {
        let app = if i % 2 == 0 { app_a.clone() } else { app_b.clone() };
        let addr = unique_addr(0x50, i);
        let body = ckb_req(&format!("fanout-{i}"), &addr, 10_000);
        let peer = ip(50 + i);
        handles.push(tokio::spawn(async move { post_claim(&app, peer, body).await }));
    }
    for h in handles {
        let (status, body) = h.await.unwrap();
        assert_eq!(status, StatusCode::OK, "distinct-IP intake failed: {body}");
    }

    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM claims")
        .fetch_one(&state_a.pool)
        .await
        .unwrap();
    // 1 (dedup target) + 30 (same-addr burst) + 60 (same-IP burst) + 200 (distinct-IP fanout)
    assert_eq!(rows, 291);
    cleanup_db(&db);
}

/// Shared mock node wrapper that counts `send_transaction` calls per hash.
#[cfg(feature = "local-mock")]
struct CountingNode {
    inner: LocalNode,
    sends: Mutex<HashMap<String, usize>>,
}

#[cfg(feature = "local-mock")]
impl CountingNode {
    fn new(confirm_after: Duration) -> Self {
        Self {
            inner: LocalNode::new(confirm_after),
            sends: Mutex::new(HashMap::new()),
        }
    }

    fn counts(&self) -> HashMap<String, usize> {
        self.sends.lock().unwrap().clone()
    }
}

#[cfg(feature = "local-mock")]
impl MockNode for CountingNode {
    fn send_transaction(&self, tx_hash: &str, tx_hex: &[u8]) -> RpcOutcome {
        self.sends
            .lock()
            .unwrap()
            .entry(tx_hash.to_string())
            .and_modify(|n| *n += 1)
            .or_insert(1);
        self.inner.send_transaction(tx_hash, tx_hex)
    }

    fn tx_status(&self, tx_hash: &str) -> RpcOutcome {
        self.inner.tx_status(tx_hash)
    }
}

#[cfg(feature = "local-mock")]
fn sender_cfg(max_recipients: usize, confirm_after: Duration) -> SenderConfig {
    SenderConfig {
        max_recipients,
        poll_interval: Duration::from_millis(10),
        confirm_after,
        replay_base: Duration::from_millis(50),
        replay_max: Duration::from_millis(200),
    }
}

/// Two independent sender instances (separate SQLite pools, as in two
/// processes) racing on the SAME SQLite database with the same node view:
/// every claim lands in at most one batch, no outpoint is shared by two
/// batches, racing batch builds roll back whole, and each batch is sent
/// once (no duplicate disbursement).
#[cfg(feature = "local-mock")]
#[tokio::test]
async fn dual_senders_same_db_disjoint_batches_and_inputs() {
    let db = temp_db("dual-senders");
    let state_a = FaucetState::new(&db, QuotaConfig::default()).await.unwrap();
    let state_b = FaucetState::new(&db, QuotaConfig::default()).await.unwrap();
    seed_mock_inputs(&state_a, "dual-senders", 30, 0).await.unwrap();
    let app_a = router(state_a.clone());
    let app_b = router(state_b.clone());

    for i in 0..200u32 {
        let app = if i % 2 == 0 { &app_a } else { &app_b };
        let addr = unique_addr(0x60, i);
        let (status, body) = post_claim(app, ip(i), ckb_req(&format!("send-{i}"), &addr, 10_000)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let node = Arc::new(CountingNode::new(Duration::from_millis(30)));
    let sender_a = Arc::new(Sender::new(
        state_a.clone(),
        node.clone(),
        Arc::new(MockEngine::new()),
        sender_cfg(20, Duration::from_millis(30)),
    ));
    let sender_b = Arc::new(Sender::new(
        state_b.clone(),
        node.clone(),
        Arc::new(MockEngine::new()),
        sender_cfg(20, Duration::from_millis(30)),
    ));

    let mut created_a = 0;
    let mut created_b = 0;
    let mut confirmed = 0;
    for _ in 0..60 {
        let (ra, rb) = tokio::join!(sender_a.tick(), sender_b.tick());
        created_a += ra.unwrap().batches_created;
        created_b += rb.unwrap().batches_created;
        confirmed = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM claims WHERE status = 'confirmed'")
            .fetch_one(&state_a.pool)
            .await
            .unwrap();
        if confirmed == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(confirmed, 200, "all 200 claims confirmed by dual senders");

    let batches: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM batches")
        .fetch_one(&state_a.pool)
        .await
        .unwrap();
    assert_eq!(batches, 10, "200 claims / 20 per batch = 10 batches");
    assert_eq!((created_a + created_b) as i64, batches, "racing batch builds rolled back whole");

    // Every send was for a distinct persisted batch hash (zero duplicate sends).
    let counts = node.counts();
    assert_eq!(counts.len() as i64, batches);
    assert!(counts.values().all(|&n| n == 1), "no duplicate broadcast for the same batch: {counts:?}");

    // Non-vacuous outpoint check: decode persisted tx payloads and compare
    // against occupancy rows + cross-batch union (a GROUP BY on the PRIMARY
    // KEY of input_occupancies alone would be tautological).
    let batch_payloads: Vec<(i64, Vec<u8>)> = sqlx::query_as("SELECT id, tx_hex FROM batches ORDER BY id")
        .fetch_all(&state_a.pool)
        .await
        .unwrap();
    let occupancy: Vec<(i64, Vec<u8>, i64)> =
        sqlx::query_as("SELECT batch_id, tx_hash, output_index FROM input_occupancies")
            .fetch_all(&state_a.pool)
            .await
            .unwrap();
    assert_payload_inputs_disjoint(&batch_payloads, &occupancy);
    let unbatched_or_confirmed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM claims WHERE status != 'confirmed' OR batch_id IS NULL",
    )
    .fetch_one(&state_a.pool)
    .await
    .unwrap();
    assert_eq!(unbatched_or_confirmed, 0);
    cleanup_db(&db);
}

/// Non-vacuous cross-batch input-disjointness check: `input_occupancies` has
/// a PRIMARY KEY on `(tx_hash, output_index)`, so a SQL `GROUP BY ... HAVING
/// COUNT(*) > 1` on that table alone can NEVER fail. Instead, decode every
/// batch's persisted transaction payload (`MockTx` JSON), verify it matches
/// that batch's occupancy rows 1-to-1, and verify the union of payload
/// outpoints across ALL batches has no duplicate.
#[cfg(feature = "local-mock")]
fn assert_payload_inputs_disjoint(batches: &[(i64, Vec<u8>)], occupancy: &[(i64, Vec<u8>, i64)]) {
    let mut seen = HashSet::new();
    let mut total_payload_inputs = 0usize;
    for (batch_id, tx_hex) in batches {
        let tx: Value = serde_json::from_slice(tx_hex).expect("mock tx JSON");
        let mut payload_ops: Vec<(String, i64)> = tx["inputs"]
            .as_array()
            .expect("mock tx inputs")
            .iter()
            .map(|i| {
                (
                    i["tx_hash"].as_str().unwrap().trim_start_matches("0x").to_string(),
                    i["output_index"].as_i64().unwrap(),
                )
            })
            .collect();
        let mut db_ops: Vec<(String, i64)> = occupancy
            .iter()
            .filter(|(bid, _, _)| bid == batch_id)
            .map(|(_, h, idx)| (hex_encode(h), *idx))
            .collect();
        payload_ops.sort();
        db_ops.sort();
        assert_eq!(payload_ops, db_ops, "batch {batch_id} payload inputs != occupancy rows");
        total_payload_inputs += payload_ops.len();
        for op in payload_ops {
            assert!(seen.insert(op.clone()), "outpoint {op:?} spent by more than one batch payload");
        }
    }
    assert_eq!(seen.len(), total_payload_inputs);
}

#[cfg(feature = "local-mock")]
#[test]
fn payload_overlap_detector_catches_shared_outpoint() {
    let mk_tx = |op: &str| {
        serde_json::to_vec(&json!({
            "version": 0, "asset": "ckb",
            "inputs": [{"tx_hash": op, "output_index": 0}],
            "outputs": [], "fee_base": 1000, "note": "test"
        }))
        .unwrap()
    };
    let shared = "ab".repeat(32);
    let batches = vec![(1, mk_tx(&shared)), (2, mk_tx(&shared))];
    // Matching occupancy rows isolate the cross-batch intersection check
    // (rather than tripping the payload-vs-occupancy equality check).
    let occ = vec![
        (1, vec![0xab; 32], 0),
        (2, vec![0xab; 32], 0),
    ];
    let result = std::panic::catch_unwind(|| assert_payload_inputs_disjoint(&batches, &occ));
    assert!(result.is_err(), "overlap detector must reject two batches sharing an outpoint");
}

/// Node adapter whose first `send_transaction` times out (Unclear) and whose
/// first status lookups report NotFound, forcing the dual senders to race a
/// spaced replay of the persisted bytes.
#[cfg(feature = "local-mock")]
struct TimeoutOnceNode {
    inner: LocalNode,
    sends: Mutex<Vec<(String, Vec<u8>)>>,
}

#[cfg(feature = "local-mock")]
impl TimeoutOnceNode {
    fn new() -> Self {
        Self {
            inner: LocalNode::new(Duration::ZERO),
            sends: Mutex::new(Vec::new()),
        }
    }
}

#[cfg(feature = "local-mock")]
impl MockNode for TimeoutOnceNode {
    fn send_transaction(&self, tx_hash: &str, tx_hex: &[u8]) -> RpcOutcome {
        let mut sends = self.sends.lock().unwrap();
        let first = sends.is_empty();
        sends.push((tx_hash.to_string(), tx_hex.to_vec()));
        drop(sends);
        if first {
            // Bytes may have arrived, but the caller saw a timeout; do NOT
            // register in the local mempool yet so status reports NotFound.
            return RpcOutcome::Unclear("simulated gateway timeout".into());
        }
        self.inner.send_transaction(tx_hash, tx_hex)
    }

    fn tx_status(&self, tx_hash: &str) -> RpcOutcome {
        self.inner.tx_status(tx_hash)
    }
}

/// When two senders race recovery of an unclear batch, both may observe
/// NotFound after the backoff and resubmit — but ONLY the exact persisted
/// bytes/hash (never a rebuilt second batch or a second payment).
#[cfg(feature = "local-mock")]
#[tokio::test]
async fn dual_senders_unclear_replay_uses_persisted_bytes_only() {
    let db = temp_db("dual-replay");
    let state_a = FaucetState::new(&db, QuotaConfig::default()).await.unwrap();
    let state_b = FaucetState::new(&db, QuotaConfig::default()).await.unwrap();
    seed_mock_inputs(&state_a, "dual-replay", 4, 0).await.unwrap();
    let app = router(state_a.clone());
    let addr = LockScript::short_address(&[0x77; 20]);
    for i in 0..5u32 {
        let (status, body) = post_claim(&app, ip(i), ckb_req(&format!("rp-{i}"), &addr, 10_000)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let node = Arc::new(TimeoutOnceNode::new());
    let sender_a = Sender::new(
        state_a.clone(),
        node.clone(),
        Arc::new(MockEngine::new()),
        sender_cfg(100, Duration::ZERO),
    );
    let sender_b = Sender::new(
        state_b.clone(),
        node.clone(),
        Arc::new(MockEngine::new()),
        sender_cfg(100, Duration::ZERO),
    );

    let (ra, rb) = tokio::join!(sender_a.tick(), sender_b.tick());
    assert_eq!(ra.unwrap().batches_created + rb.unwrap().batches_created, 1);

    // Drive ticks until confirmation (the replay may be confirmed on the 2nd
    // or 3rd tick depending on whether the peer's reconcile observes the
    // batch before or after the first sender records its unclear outcome).
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (ra, rb) = tokio::join!(sender_a.tick(), sender_b.tick());
        ra.unwrap();
        rb.unwrap();
        let done: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM claims WHERE status = 'confirmed'")
            .fetch_one(&state_a.pool)
            .await
            .unwrap();
        if done == 5 {
            break;
        }
    }

    let sends = node.sends.lock().unwrap().clone();
    assert!(sends.len() >= 2, "timed-out batch was replayed");
    assert!(sends.iter().all(|(h, bytes)| *h == sends[0].0 && *bytes == sends[0].1));
    let (stored_hash, stored_hex): (String, Vec<u8>) =
        sqlx::query_as("SELECT tx_hash, tx_hex FROM batches")
            .fetch_one(&state_a.pool)
            .await
            .unwrap();
    assert_eq!(sends[0].0, stored_hash);
    assert_eq!(sends[0].1, stored_hex);

    let batches: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM batches")
        .fetch_one(&state_a.pool)
        .await
        .unwrap();
    assert_eq!(batches, 1, "replay never creates a second batch");
    let confirmed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM claims WHERE status = 'confirmed'")
        .fetch_one(&state_a.pool)
        .await
        .unwrap();
    assert_eq!(confirmed, 5);
    cleanup_db(&db);
}
