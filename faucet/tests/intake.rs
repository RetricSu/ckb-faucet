//! Integration tests for the intake service. Covers, per task:
//! dual-asset valid intake, concurrent same-request retry writes one row,
//! same-request different params conflict, concurrent quota boundary,
//! and survival across a "restart" (new pool on the same db file).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use faucet::address::{LockScript, SIGHASH_CODE_HASH, HASH_TYPE_DATA, HASH_TYPE_TYPE};
use faucet::routes::router;
use faucet::{
    beijing_month_range, connect, ClaimRow, FaucetState, QuotaConfig, ServiceMode,
};
use serde_json::{json, Value};
use sqlx::Connection;
use tower::ServiceExt;

// 2026-12-01 15:59:59 UTC == 2026-11-30 23:59:59 Beijing (one second before month flip)
const T_NOV_LAST_SEC: i64 = 1_796_054_399;
// 2026-12-01 16:00:00 UTC == 2026-12-01 00:00:00 Beijing
const T_DEC_FIRST_SEC: i64 = 1_796_054_400;

const ADDR_A: &str = "ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz"; // args 0xab*20, legacy short
const ADDR_A_NEW: &str = "ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsqdt4w46h2at4w46h2at4w46h2at4w46h2ctv4n4g"; // same lock, CKB2021

fn temp_db(name: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "faucet-test-{name}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    path.to_string_lossy().into_owned()
}

async fn test_state(db: &str, now_secs: i64, quotas: QuotaConfig) -> Arc<FaucetState> {
    let clock = Arc::new(AtomicI64::new(now_secs));
    Arc::new(FaucetState {
        pool: connect(db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas,
        mode: ServiceMode::PudgeReal,
        cwbtc_real: true,
    })
}

fn build_app(state: Arc<FaucetState>) -> axum::Router {
    router(state)
}

async fn post_claim(
    app: &axum::Router,
    ip: IpAddr,
    body: Value,
) -> (StatusCode, Value) {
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

async fn row_count(state: &FaucetState) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM claims")
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn cwbbtc_restricted_to_standard_sighash_lock() {
    // cWBTC only accepts the standard Pudge secp256k1-blake160 sighash lock
    // (correct code_hash, hash_type=type, 20-byte args) in any supported
    // encoding; CKB keeps the wider acceptance. hash_type 3 is reserved and
    // rejected at the address layer.
    let db = temp_db("cwbtc-sighash");
    let state = test_state(&db, T_DEC_FIRST_SEC, QuotaConfig::default()).await;
    let app = build_app(state);
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let sighash_args = [0xabu8; 20];
    // full-type encoding of the standard lock, but as asset=ckb must be OK first
    let full_type = LockScript::new_full_address(&SIGHASH_CODE_HASH, HASH_TYPE_TYPE, &sighash_args);
    let (s, _b) = post_claim(&app, ip, json!({"asset":"cwbtc","address":full_type,"amount":100,"request_id":"w-full-type"})).await;
    assert_eq!(s, StatusCode::OK, "CKB2021 full-type of the standard lock is accepted for cwbtc");

    // same lock with hash_type=data (0) -> not the standard lock -> 400
    let full_data = LockScript::new_full_address(&SIGHASH_CODE_HASH, HASH_TYPE_DATA, &sighash_args);
    let (s, b) = post_claim(&app, ip, json!({"asset":"cwbtc","address":full_data,"amount":100,"request_id":"w-full-data"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "cwbtc rejects hash_type=data: {}", b);

    // same shape but hash_type=data1 (2) / data2 (4) -> 400 for cwbtc
    for ht in [2u8, 4] {
        let addr = LockScript::new_full_address(&SIGHASH_CODE_HASH, ht, &sighash_args);
        let (s, _b) = post_claim(&app, ip, json!({"asset":"cwbtc","address":addr,"amount":100,"request_id":format!("w-ht{ht}")})).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "cwbtc rejects hash_type={ht}");
    }

    // wrong code_hash entirely -> 400 for cwbtc, 200 for ckb
    let other = LockScript::new_full_address(&[0xcc; 32], HASH_TYPE_TYPE, &sighash_args);
    let (s, _b) = post_claim(&app, ip, json!({"asset":"cwbtc","address":other.clone(),"amount":100,"request_id":"w-other"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "cwbtc rejects non-sighash code_hash");
    let (s, _b) = post_claim(&app, ip, json!({"asset":"ckb","address":other,"amount":10000,"request_id":"k-other"})).await;
    assert_eq!(s, StatusCode::OK, "ckb still accepts non-standard locks");

    // standard code_hash + type but args length != 20 -> 400 for cwbtc
    let long_args = LockScript::new_full_address(&SIGHASH_CODE_HASH, HASH_TYPE_TYPE, &[0xabu8; 21]);
    let (s, _b) = post_claim(&app, ip, json!({"asset":"cwbtc","address":long_args,"amount":100,"request_id":"w-long"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "cwbtc rejects args != 20 bytes");

    // hash_type 3 is reserved: rejected for any asset at the address layer
    let ht3 = LockScript::new_full_address(&SIGHASH_CODE_HASH, 3, &sighash_args);
    let (s, _b) = post_claim(&app, ip, json!({"asset":"ckb","address":ht3,"amount":10000,"request_id":"k-ht3"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "hash_type 3 rejected");
    // data1 (2) and data2 (4) are valid encodings, accepted for ckb
    for ht in [2u8, 4] {
        let addr = LockScript::new_full_address(&SIGHASH_CODE_HASH, ht, &sighash_args);
        let (s, _b) = post_claim(&app, ip, json!({"asset":"ckb","address":addr,"amount":10000,"request_id":format!("k-ht{ht}")})).await;
        assert_eq!(s, StatusCode::OK, "ckb accepts hash_type={ht}");
    }
    std::fs::remove_file(&db).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn aborted_request_future_leaves_no_open_write_txn() {
    // Dropping/cancelling concurrent HTTP request futures mid-transaction (or
    // while queued for BEGIN IMMEDIATE) must not strand a write transaction
    // on a pooled connection: subsequent writes proceed immediately, committed
    // rows stay intact, idempotent retries dedupe cleanly, and quota
    // occupation reflects exactly the committed rows (no ghost/partial rows).
    // Regression: sqlx 0.8 `Pool::begin_with("BEGIN IMMEDIATE")` awaits
    // `lock_handle()` after starting the transaction on the worker thread;
    // cancellation in that window returned a dirty pooled connection and
    // caused `begin_with at non-zero transaction depth` + `database is locked`.
    let db = temp_db("abort");
    let state = test_state(&db, T_DEC_FIRST_SEC, QuotaConfig::default()).await;
    let app = build_app(state.clone());
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    // Seed one committed claim and an idempotency anchor.
    let (s0, b0) = post_claim(&app, ip, ckb_req("abort-anchor", ADDR_A, 10_000)).await;
    assert_eq!(s0, StatusCode::OK);

    // Race 32 concurrent POST /api/claims futures across 4 worker threads and
    // drop even-numbered ones at staggered points straddling the write-lock
    // release (0.5ms..6.8ms vs a 5ms hold) while odd-numbered ones run to
    // completion. Thus cancellations hit both queued BEGIN IMMEDIATE calls
    // and active claim_work transactions, and every interleaving is verified.
    // Hold the SQLite write lock briefly so all 32 racing requests contend
    // inside BEGIN IMMEDIATE (not just pool.acquire).
    let blocker = state.pool.acquire().await.unwrap();
    let mut blocker_conn = blocker.detach();
    let blocker_tx = blocker_conn.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(33));

    let mut handles = Vec::new();
    for i in 0..32u32 {
        let app = app.clone();
        let barrier = barrier.clone();
        let rid = format!("abort-{i}");
        let addr = LockScript::short_address(&[i as u8 + 1; 20]);
        let body = ckb_req(&rid, &addr, 10_000);
        handles.push(tokio::spawn(async move {
            let req = Request::builder()
                .method("POST")
                .uri("/api/claims")
                .header("content-type", "application/json")
                .extension(ConnectInfo(SocketAddr::new(ip, 0)))
                .body(Body::from(body.to_string()))
                .unwrap();
            barrier.wait().await;
            let fut = app.oneshot(req);
            if i % 2 == 0 {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep(std::time::Duration::from_micros(500 + (i as u64 % 8) * 900)) => None,
                    res = fut => Some(res.unwrap()),
                }
            } else {
                Some(fut.await.unwrap())
            }
        }));
    }
    barrier.wait().await;
    // Give the racers a moment to queue on BEGIN IMMEDIATE before releasing
    // the write lock; the 0.5ms..6.8ms cancellation timers straddle this 5ms
    // release so both queued BEGIN IMMEDIATE and active claim_work futures
    // are dropped in flight.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    blocker_tx.rollback().await.unwrap();

    for (i, h) in handles.into_iter().enumerate() {
        let res = h.await.unwrap();
        if i % 2 == 1 {
            let resp = res.expect("non-cancelled request must complete");
            assert_eq!(resp.status(), StatusCode::OK, "non-cancelled request {i} failed");
        }
    }

    // A leaked write txn on a pooled connection would stall the next
    // BEGIN IMMEDIATE past the 5s busy_timeout.
    let (s1, b1) = post_claim(&app, ip, ckb_req("abort-final", ADDR_A, 10_000)).await;
    assert_eq!(s1, StatusCode::OK, "writes still work after aborted futures");
    assert_eq!(b1["deduped"], false);

    // Every committed row is complete and consistent; no partial/ghost rows.
    let (rows, total_base): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(amount_base), 0) FROM claims WHERE source_ip = ?",
    )
    .bind(ip.to_string())
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(total_base, rows * 10_000, "every claim occupies exact quota");
    assert!((2..=34).contains(&rows), "anchor + final + 0..32 concurrent rows, got {rows}");

    // Retrying every raced request_id must deterministically converge: either
    // dedupe to its committed row (same id, params unchanged) or insert once.
    for i in 0..32u32 {
        let rid = format!("abort-{i}");
        let addr = LockScript::short_address(&[i as u8 + 1; 20]);
        let (status, body) = post_claim(&app, ip, ckb_req(&rid, &addr, 10_000)).await;
        assert_eq!(status, StatusCode::OK, "retry of {rid} failed: {body}");
        // A retry with conflicting params must be a 409, never a second row.
        let (conflict, _) = post_claim(&app, ip, ckb_req(&rid, ADDR_A, 10_000)).await;
        assert_eq!(conflict, StatusCode::CONFLICT);
    }
    let final_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM claims WHERE source_ip = ?")
        .bind(ip.to_string())
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(final_rows, 34, "1 anchor + 32 raced claims + 1 final claim");

    let (s2, b2) = post_claim(&app, ip, ckb_req("abort-anchor", ADDR_A, 10_000)).await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(b2["id"], b0["id"], "idempotent retry returns the original id");
    assert_eq!(b2["deduped"], true);

    // A fresh pool on the same file can take the write lock at once.
    let probe = connect(&db).await.unwrap();
    let tx = probe.begin_with("BEGIN IMMEDIATE").await.unwrap();
    tx.rollback().await.unwrap();
    drop(probe);
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn dual_asset_valid_intake() {
    let db = temp_db("dual");
    let state = test_state(&db, T_DEC_FIRST_SEC, QuotaConfig::default()).await;
    let app = build_app(state.clone());

    let (s1, b1) = post_claim(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), ckb_req("r-ckb", ADDR_A, 10_000)).await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(b1["id"], 1);
    assert_eq!(b1["status"], "queued");
    assert_eq!(b1["deduped"], false);

    let addr_b = LockScript::short_address(&[0x42; 20]);
    let (s2, b2) = post_claim(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), cwbtc_req("r-cwbtc", &addr_b)).await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(b2["status"], "queued");

    // GET round-trip
    let (s3, b3) = get_claim(&app, b2["id"].as_i64().unwrap()).await;
    assert_eq!(s3, StatusCode::OK);
    assert_eq!(b3["asset"], "cwbtc");
    assert_eq!(b3["amount"], 100);
    assert_eq!(b3["amount_base"], 10_000_000_000i64);
    assert_eq!(b3["status"], "queued");
    assert_eq!(b3["request_id"], "r-cwbtc");

    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn rejects_invalid_asset_address_amount() {
    let db = temp_db("invalid");
    let state = test_state(&db, T_DEC_FIRST_SEC, QuotaConfig::default()).await;
    let app = build_app(state);

    let cases = vec![
        json!({"asset": "usdt", "address": ADDR_A, "amount": 10_000, "request_id": "x1"}),
        json!({"asset": "ckb", "address": "ckb1qyq2h2at4w46h2at4w46h2at4w46h2at4w4sdm5gm7", "amount": 10_000, "request_id": "x2"}), // mainnet
        json!({"asset": "ckb", "address": "ckt1qqqqqqqq", "amount": 10_000, "request_id": "x3"}),
        json!({"asset": "ckb", "address": ADDR_A, "amount": 5_000, "request_id": "x4"}), // not an allowed amount
        json!({"asset": "ckb", "address": ADDR_A, "amount": 10_000.5, "request_id": "x5"}), // non-integer
        json!({"asset": "cwbtc", "address": ADDR_A, "amount": 50, "request_id": "x6"}), // only 100 allowed
        json!({"asset": "ckb", "address": ADDR_A, "amount": 10_000, "request_id": ""}),
    ];
    for (i, body) in cases.into_iter().enumerate() {
        let (status, _b) = post_claim(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "case {i}");
    }
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn concurrent_same_request_writes_one_row() {
    let db = temp_db("retry");
    let state = test_state(&db, T_DEC_FIRST_SEC, QuotaConfig::default()).await;
    let app = build_app(state.clone());

    let mut handles = Vec::new();
    for _ in 0..8 {
        let app = app.clone();
        handles.push(tokio::spawn(async move {
            post_claim(
                &app,
                IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)),
                ckb_req("shared-retry", ADDR_A, 100_000),
            )
            .await
        }));
    }
    let mut ids = Vec::new();
    for h in handles {
        let (status, body) = h.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        ids.push(body["id"].as_i64().unwrap());
    }
    assert!(ids.iter().all(|&id| id == ids[0]), "all retries return the same id: {ids:?}");
    assert_eq!(row_count(&state).await, 1, "exactly one row written");
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn same_request_different_params_conflicts() {
    let db = temp_db("conflict");
    let state = test_state(&db, T_DEC_FIRST_SEC, QuotaConfig::default()).await;
    let app = build_app(state.clone());

    let (s1, b1) = post_claim(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), ckb_req("conf", ADDR_A, 10_000)).await;
    assert_eq!(s1, StatusCode::OK);

    // different amount -> 409
    let (s2, b2) = post_claim(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), ckb_req("conf", ADDR_A, 100_000)).await;
    assert_eq!(s2, StatusCode::CONFLICT);
    assert_eq!(b2["error"], "request_conflict");

    // different address -> 409
    let addr_b = LockScript::short_address(&[0x42; 20]);
    let (s3, _b3) = post_claim(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), ckb_req("conf", &addr_b, 10_000)).await;
    assert_eq!(s3, StatusCode::CONFLICT);

    // different asset -> 409
    let (s4, _b4) = post_claim(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), cwbtc_req("conf", ADDR_A)).await;
    assert_eq!(s4, StatusCode::CONFLICT);

    assert_eq!(row_count(&state).await, 1);

    // same request_id + same params, but the address re-encoded in CKB2021
    // full form -> normalized params match -> original id, still one row.
    let (s5, b5) = post_claim(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), ckb_req("conf", ADDR_A_NEW, 10_000)).await;
    assert_eq!(s5, StatusCode::OK);
    assert_eq!(b5["id"], b1["id"]);
    assert_eq!(b5["deduped"], true);
    assert_eq!(row_count(&state).await, 1);
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn ckb_monthly_boundary_concurrent() {
    // Claims made at T_NOV_LAST_SEC belong to November (Beijing). Three
    // concurrent 100,000 CKB claims fill the 300,000 monthly quota exactly;
    // the 4th must fail. After the Beijing month flips, the quota resets.
    let db = temp_db("ckb-month");
    let state = test_state(&db, T_NOV_LAST_SEC, QuotaConfig::default()).await;
    let app = build_app(state.clone());

    let mut handles = Vec::new();
    for _ in 0..4 {
        let app = app.clone();
        handles.push(tokio::spawn(async move {
            post_claim(
                &app,
                IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2)),
                ckb_req(&format!("m-{}-{}", std::process::id(), rand_suffix()), ADDR_A, 100_000),
            )
            .await
        }));
    }
    let mut oks = 0;
    let mut quota_hits = 0;
    for h in handles {
        let (status, _) = h.await.unwrap();
        match status {
            StatusCode::OK => oks += 1,
            StatusCode::TOO_MANY_REQUESTS => quota_hits += 1,
            s => panic!("unexpected status {s}"),
        }
    }
    assert_eq!(oks, 3, "exactly the 300,000 CKB monthly boundary");
    assert_eq!(quota_hits, 1);
    assert_eq!(row_count(&state).await, 3);

    // Beijing natural month flip: one second later it is December in Beijing
    // and the per-address quota starts fresh.
    drop(app);
    drop(state);
    let state2 = test_state(&db, T_DEC_FIRST_SEC, QuotaConfig::default()).await;
    let app2 = build_app(state2);
    let (s, _b) = post_claim(&app2, IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2)), ckb_req("m-dec", ADDR_A, 100_000)).await;
    assert_eq!(s, StatusCode::OK, "Beijing natural month rolled over");
    std::fs::remove_file(&db).ok();
}

fn rand_suffix() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    format!(
        "{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

#[tokio::test]
async fn beijing_month_range_math() {
    // 2026-12-01 16:00:00 UTC is Dec 1 00:00 Beijing -> month starts exactly there.
    let (start, end) = beijing_month_range(T_DEC_FIRST_SEC);
    assert_eq!(start, T_DEC_FIRST_SEC);
    assert_eq!(end, T_DEC_FIRST_SEC + 31 * 86_400); // Dec has 31 days
    let (start2, _) = beijing_month_range(T_NOV_LAST_SEC);
    assert_eq!(start2, T_DEC_FIRST_SEC - 30 * 86_400); // Nov 1 00:00 Beijing
}

#[tokio::test]
async fn cwbtc_cooldown_concurrent_and_rolling_windows() {
    // Per-address 10-minute cooldown: two concurrent claims from one address
    // -> one accepted, one rejected.
    let db = temp_db("cwbtc-cooldown");
    let state = test_state(&db, T_DEC_FIRST_SEC, QuotaConfig::default()).await;
    let app = build_app(state.clone());
    let mut handles = Vec::new();
    for i in 0..2 {
        let app = app.clone();
        handles.push(tokio::spawn(async move {
            post_claim(
                &app,
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
                cwbtc_req(&format!("c-{i}-{}", rand_suffix()), ADDR_A),
            )
            .await
        }));
    }
    let mut oks = 0;
    let mut quota_hits = 0;
    for h in handles {
        match h.await.unwrap().0 {
            StatusCode::OK => oks += 1,
            StatusCode::TOO_MANY_REQUESTS => quota_hits += 1,
            s => panic!("unexpected status {s}"),
        }
    }
    assert_eq!((oks, quota_hits), (1, 1), "per-address 10-min cooldown");
    std::fs::remove_file(&db).ok();

    // Per-address rolling 24h limit is 3: with the clock jumping past the
    // 10-minute cooldown between claims, claims 1-3 succeed and the 4th is
    // rejected by the rolling window; a different address at the same instant
    // is still accepted (the window is per address, not global).
    let db = temp_db("cwbtc-rolling");
    let clock = Arc::new(AtomicI64::new(T_DEC_FIRST_SEC));
    let pool = connect(&db).await.unwrap();
    let state = Arc::new(FaucetState {
        pool,
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: true,
    });
    let app = build_app(state);
    for i in 0..3u8 {
        clock.store(T_DEC_FIRST_SEC + 601 * i as i64, Ordering::SeqCst);
        let (status, _) = post_claim(
            &app,
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)),
            cwbtc_req(&format!("r-{i}"), ADDR_A),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "claim {i} within rolling window");
    }
    clock.store(T_DEC_FIRST_SEC + 601 * 3, Ordering::SeqCst);
    let (s4, _b4) = post_claim(&app, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)), cwbtc_req("r-3", ADDR_A)).await;
    assert_eq!(s4, StatusCode::TOO_MANY_REQUESTS, "4th claim in 24h per address rejected");
    let addr_b = LockScript::short_address(&[0x42; 20]);
    let (s5, _b5) = post_claim(&app, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)), cwbtc_req("r-other", &addr_b)).await;
    assert_eq!(s5, StatusCode::OK, "different address unaffected by ADDR_A's rolling window");
    std::fs::remove_file(&db).ok();

    // Per-IP 60-second cooldown: distinct addresses cannot bypass it.
    let db = temp_db("cwbtc-ipcool");
    let state = test_state(&db, T_DEC_FIRST_SEC, QuotaConfig::default()).await;
    let app = build_app(state);
    let mut oks = 0;
    for i in 0..3u8 {
        let addr = LockScript::short_address(&[i + 1; 20]);
        let (status, _) = post_claim(&app, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 30)), cwbtc_req(&format!("g-{i}"), &addr)).await;
        if status == StatusCode::OK {
            oks += 1;
        }
    }
    assert_eq!(oks, 1, "per-IP 60s cooldown blocks the rest");
    std::fs::remove_file(&db).ok();

    // Global 24h boundary with an injected small limit: advance 61s per claim
    // so both cooldowns pass; global limit 5 -> 5 ok, 6th rejected.
    let db = temp_db("cwbtc-global");
    let small = QuotaConfig {
        cwbtc_global_24h: 5,
        ..QuotaConfig::default()
    };
    let clock = Arc::new(AtomicI64::new(T_DEC_FIRST_SEC));
    let pool = connect(&db).await.unwrap();
    let state = Arc::new(FaucetState {
        pool,
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: small,
        mode: ServiceMode::PudgeReal,
        cwbtc_real: true,
    });
    let app = build_app(state);
    let mut oks = 0;
    let mut quota_hits = 0;
    for i in 0..6u8 {
        clock.store(T_DEC_FIRST_SEC + 61 * (i as i64 + 1), Ordering::SeqCst);
        let addr = LockScript::short_address(&[0xa0 + i; 20]);
        match post_claim(&app, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 40)), cwbtc_req(&format!("gg-{i}"), &addr)).await.0 {
            StatusCode::OK => oks += 1,
            StatusCode::TOO_MANY_REQUESTS => quota_hits += 1,
            s => panic!("unexpected status {s}"),
        }
    }
    assert_eq!((oks, quota_hits), (5, 1), "global 24h limit 5 boundary");
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn survives_restart_new_pool() {
    let db = temp_db("restart");
    let state = test_state(&db, T_DEC_FIRST_SEC, QuotaConfig::default()).await;
    let app = build_app(state.clone());
    let (status, body) = post_claim(&app, IpAddr::V4(Ipv4Addr::LOCALHOST), ckb_req("keep-me", ADDR_A, 300_000)).await;
    assert_eq!(status, StatusCode::OK);
    let id = body["id"].as_i64().unwrap();

    // Simulate a restart: drop everything, reopen the same db file.
    drop(app);
    drop(state);
    let state2 = test_state(&db, T_DEC_FIRST_SEC + 60, QuotaConfig::default()).await;
    let app2 = build_app(state2.clone());
    let (s2, b2) = get_claim(&app2, id).await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(b2["request_id"], "keep-me");
    assert_eq!(b2["status"], "queued");

    // Quota occupation also survived: same lock can no longer take 10_000 CKB
    // this month (300,000 already used).
    let (s3, _b3) = post_claim(&app2, IpAddr::V4(Ipv4Addr::LOCALHOST), ckb_req("too-much", ADDR_A_NEW, 10_000)).await;
    assert_eq!(s3, StatusCode::TOO_MANY_REQUESTS);

    // pending_claims extension point sees the queued row.
    let pending: Vec<ClaimRow> = faucet::pending_claims(&state2).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, id);
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn forwarded_clients_share_a_peer_but_not_an_ip_quota() {
    let db = temp_db("proxy-quota");
    let quotas = QuotaConfig {
        ckb_ip_24h: 10_000,
        ..QuotaConfig::default()
    };
    let state = test_state(&db, T_DEC_FIRST_SEC, quotas).await;
    let app = faucet::routes::router_with_proxy_hops(state.clone(), 2);
    let peer: SocketAddr = "192.0.2.1:443".parse().unwrap();
    for (id, chain, expected) in [
        ("short-chain", "192.0.2.2", StatusCode::BAD_REQUEST),
        ("first-client", "203.0.113.1, 192.0.2.2", StatusCode::OK),
        ("second-client", "203.0.113.2, 192.0.2.2", StatusCode::OK),
        ("same-client", "198.51.100.1, 203.0.113.1, 192.0.2.2", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let req = Request::builder()
            .method("POST")
            .uri("/api/claims")
            .header("content-type", "application/json")
            .header("x-forwarded-for", chain)
            .extension(ConnectInfo(peer))
            .body(Body::from(ckb_req(id, ADDR_A, 10_000).to_string()))
            .unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), expected, "{id}");
    }
    let ips: Vec<String> = sqlx::query_scalar("SELECT source_ip FROM claims ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert_eq!(ips, ["203.0.113.1", "203.0.113.2"]);
}
