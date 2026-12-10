//! Integration tests for the local mock sender. Covers, per task:
//! both assets reaching confirmed end to end, multiple same-asset claims in
//! one batch, concurrent/duplicate ticks never double-picking claims or
//! inputs, insufficient inventory leaving claims queued, and an unclear mock
//! RPC keeping the original hash and occupancy.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicI64, Ordering};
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
use faucet::{connect, FaucetState, QuotaConfig};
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
        SenderConfig {
            max_recipients: 100,
            poll_interval: Duration::from_millis(50),
            confirm_after: Duration::ZERO,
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
        SenderConfig {
            max_recipients: 100,
            poll_interval: Duration::from_millis(50),
            confirm_after: Duration::ZERO,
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
