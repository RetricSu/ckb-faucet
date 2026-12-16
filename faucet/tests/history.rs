//! Integration tests for global claim history (`GET /api/claims/history`).
//! Covers docs/global-claim-history-design.md §5.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use faucet::routes::router;
use faucet::{
    claim_history_sql, connect, FaucetState, QuotaConfig, ServiceMode, CWBTC_CLAIM_BASE,
};
use serde_json::{json, Value};
use sqlx::Row;
use tower::ServiceExt;

const T_BASE: i64 = 1_796_054_400;
const ADDR_SHORT: &str = "ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz";
const ADDR_FULL: &str = "ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsqdt4w46h2at4w46h2at4w46h2at4w46h2ctv4n4g";

fn temp_db(name: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "faucet-history-{name}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    path.to_string_lossy().into_owned()
}

fn generous_quotas() -> QuotaConfig {
    QuotaConfig {
        ckb_monthly_per_lock: 100_000_000,
        ckb_ip_24h: 100_000_000,
        cwbtc_address_cooldown: 0,
        cwbtc_ip_cooldown: 0,
        cwbtc_addr_24h: 1_000,
        cwbtc_ip_24h: 1_000,
        cwbtc_global_24h: 1_000,
    }
}

async fn test_state(db: &str, now_secs: i64) -> Arc<FaucetState> {
    let clock = Arc::new(AtomicI64::new(now_secs));
    Arc::new(FaucetState {
        pool: connect(db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: generous_quotas(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: true,
    })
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

async fn get_json(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn empty_db_and_route_not_swallowed_by_id() {
    let db = temp_db("empty");
    let state = test_state(&db, T_BASE).await;
    let app = router(state);

    let (status, body) = get_json(&app, "/api/claims/history").await;
    assert_eq!(status, StatusCode::OK, "route must not be swallowed by /api/claims/{{id}}");
    assert_eq!(body["items"], json!([]));
    assert!(body["next_before"].is_null());
}

#[tokio::test]
async fn pagination_no_dup_no_gap_descending_and_keyset_stable_under_inserts() {
    let db = temp_db("pagination");
    let state = test_state(&db, T_BASE).await;
    let app = router(state);
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let mut initial_ids = Vec::new();
    for i in 0..13 {
        let body = if i % 2 == 0 {
            json!({
                "asset": "ckb",
                "address": ADDR_FULL,
                "amount": 10000,
                "request_id": format!("hist-ckb-{i}")
            })
        } else {
            json!({
                "asset": "cwbtc",
                "address": ADDR_SHORT,
                "amount": 100,
                "request_id": format!("hist-cwbtc-{i}")
            })
        };
        let (st, res) = post_claim(&app, ip, body).await;
        assert_eq!(st, StatusCode::OK);
        initial_ids.push(res["id"].as_i64().unwrap());
    }

    // Page 1
    let (st, p1) = get_json(&app, "/api/claims/history?limit=5").await;
    assert_eq!(st, StatusCode::OK);
    let p1_items = p1["items"].as_array().unwrap();
    assert_eq!(p1_items.len(), 5);
    let cursor1 = p1["next_before"].as_i64().unwrap();
    assert_eq!(cursor1, p1_items.last().unwrap()["id"].as_i64().unwrap());

    // Insert 3 new claims while paginating — keyset cursor must ignore them.
    for j in 0..3 {
        let (st, _) = post_claim(
            &app,
            ip,
            json!({
                "asset": "ckb",
                "address": ADDR_SHORT,
                "amount": 100000,
                "request_id": format!("hist-mid-insert-{j}")
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }

    // Collect remaining pages using keyset cursor.
    let mut collected: Vec<i64> = p1_items
        .iter()
        .map(|it| it["id"].as_i64().unwrap())
        .collect();
    let mut cursor = Some(cursor1);
    while let Some(before) = cursor {
        let (st, page) = get_json(&app, &format!("/api/claims/history?limit=5&before={before}")).await;
        assert_eq!(st, StatusCode::OK);
        let items = page["items"].as_array().unwrap();
        for it in items {
            collected.push(it["id"].as_i64().unwrap());
        }
        cursor = page["next_before"].as_i64();
    }

    // Verify strictly descending, no duplicates, exact match with initial_ids reversed.
    let expected: Vec<i64> = initial_ids.into_iter().rev().collect();
    assert_eq!(collected, expected);
    let unique: HashSet<i64> = collected.iter().copied().collect();
    assert_eq!(unique.len(), collected.len());

    // Exact multiple of limit: when 16 total claims exist and limit=16, next_before must be null.
    let (st, all_page) = get_json(&app, "/api/claims/history?limit=16").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(all_page["items"].as_array().unwrap().len(), 16);
    assert!(all_page["next_before"].is_null());
}

#[tokio::test]
async fn asset_filter_validation_and_limit_cap() {
    let db = temp_db("filter-and-params");
    let state = test_state(&db, T_BASE).await;
    let app = router(state.clone());
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    // Insert 55 CKB + 3 cWBTC claims.
    for i in 0..55 {
        let (st, _) = post_claim(
            &app,
            ip,
            json!({
                "asset": "ckb",
                "address": ADDR_FULL,
                "amount": 10000,
                "request_id": format!("cap-ckb-{i}")
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }
    for i in 0..3 {
        let (st, _) = post_claim(
            &app,
            ip,
            json!({
                "asset": "cwbtc",
                "address": ADDR_SHORT,
                "amount": 100,
                "request_id": format!("cap-cwbtc-{i}")
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }

    // limit=500 is capped at 50 and reports next_before.
    let (st, capped) = get_json(&app, "/api/claims/history?limit=500").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(capped["items"].as_array().unwrap().len(), 50);
    assert!(capped["next_before"].as_i64().is_some());

    // Default limit is 20.
    let (st, def) = get_json(&app, "/api/claims/history").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(def["items"].as_array().unwrap().len(), 20);

    // Asset filter: cwbtc returns 3 items with amount=100, amount_base=CWBTC_CLAIM_BASE, full address.
    let (st, cwbtc) = get_json(&app, "/api/claims/history?asset=cwbtc").await;
    assert_eq!(st, StatusCode::OK);
    let cwbtc_items = cwbtc["items"].as_array().unwrap();
    assert_eq!(cwbtc_items.len(), 3);
    assert!(cwbtc["next_before"].is_null());
    for item in cwbtc_items {
        assert_eq!(item["asset"], "cwbtc");
        assert_eq!(item["address"], ADDR_SHORT);
        assert_eq!(item["amount"], 100);
        assert_eq!(item["amount_base"], CWBTC_CLAIM_BASE);
    }

    // Asset filter: ckb returns only ckb rows (full unmasked address).
    let (st, ckb) = get_json(&app, "/api/claims/history?asset=ckb&limit=10").await;
    assert_eq!(st, StatusCode::OK);
    let ckb_items = ckb["items"].as_array().unwrap();
    assert_eq!(ckb_items.len(), 10);
    for item in ckb_items {
        assert_eq!(item["asset"], "ckb");
        assert_eq!(item["address"], ADDR_FULL);
        assert_eq!(item["amount"], 10000);
        assert_eq!(item["amount_base"], 10000);
    }

    // Bad parameters all return 400 invalid_request.
    for bad_uri in [
        "/api/claims/history?asset=btc",
        "/api/claims/history?asset=",
        "/api/claims/history?limit=0",
        "/api/claims/history?limit=-5",
        "/api/claims/history?limit=abc",
        "/api/claims/history?limit=",
        "/api/claims/history?before=abc",
        "/api/claims/history?before=",
    ] {
        let (st, err) = get_json(&app, bad_uri).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 for {bad_uri}");
        assert_eq!(err["error"], "invalid_request", "expected invalid_request for {bad_uri}");
    }
}

#[tokio::test]
async fn no_private_fields_and_batch_fields_match_get_claim() {
    let db = temp_db("batch-consistency");
    let state = test_state(&db, T_BASE).await;
    let app = router(state.clone());
    let ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9));

    // Create 4 claims: queued, batched, confirmed, rejected.
    let mut ids = Vec::new();
    for i in 0..4 {
        let (st, res) = post_claim(
            &app,
            ip,
            json!({
                "asset": "ckb",
                "address": ADDR_FULL,
                "amount": 10000,
                "request_id": format!("batch-check-{i}")
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        ids.push(res["id"].as_i64().unwrap());
    }

    // Batch 1: batched (claim ids[1])
    let b1: i64 = sqlx::query(
        "INSERT INTO batches (asset, tx_hash, tx_hex, status, created_at) \
         VALUES ('ckb', '0x1111', X'00', 'batched', ?)",
    )
    .bind(T_BASE + 10)
    .execute(&state.pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query("UPDATE claims SET status = 'batched', batch_id = ? WHERE id = ?")
        .bind(b1)
        .bind(ids[1])
        .execute(&state.pool)
        .await
        .unwrap();

    // Batch 2: confirmed (claim ids[2])
    let b2: i64 = sqlx::query(
        "INSERT INTO batches (asset, tx_hash, tx_hex, status, created_at, broadcast_at, confirmed_at) \
         VALUES ('ckb', '0x2222', X'00', 'confirmed', ?, ?, ?)",
    )
    .bind(T_BASE + 20)
    .bind(T_BASE + 25)
    .bind(T_BASE + 60)
    .execute(&state.pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query("UPDATE claims SET status = 'confirmed', batch_id = ? WHERE id = ?")
        .bind(b2)
        .bind(ids[2])
        .execute(&state.pool)
        .await
        .unwrap();

    // Batch 3: terminally rejected (claim ids[3])
    let b3: i64 = sqlx::query(
        "INSERT INTO batches (asset, tx_hash, tx_hex, status, created_at, rejected_at, rejection_reason) \
         VALUES ('ckb', '0x3333', X'00', 'batched', ?, ?, 'PoolRejectedTransactionByOutputsValidator')",
    )
    .bind(T_BASE + 30)
    .bind(T_BASE + 35)
    .execute(&state.pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query("UPDATE claims SET status = 'failed', batch_id = ? WHERE id = ?")
        .bind(b3)
        .bind(ids[3])
        .execute(&state.pool)
        .await
        .unwrap();

    let (st, hist) = get_json(&app, "/api/claims/history?limit=10").await;
    assert_eq!(st, StatusCode::OK);
    let items = hist["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);

    for item in items {
        let obj = item.as_object().unwrap();
        // Forbidden private / internal fields must never appear.
        for forbidden in [
            "source_ip",
            "request_id",
            "lock_code_hash",
            "lock_hash_type",
            "lock_args",
            "rejection_reason",
            "batch_id",
        ] {
            assert!(!obj.contains_key(forbidden), "must not expose {forbidden}");
        }

        // Cross-check against GET /api/claims/{id}.
        let id = item["id"].as_i64().unwrap();
        let (single_st, single) = get_json(&app, &format!("/api/claims/{id}")).await;
        assert_eq!(single_st, StatusCode::OK);
        assert_eq!(item["asset"], single["asset"]);
        assert_eq!(item["address"], single["address"]);
        assert_eq!(item["amount"], single["amount"]);
        assert_eq!(item["amount_base"], single["amount_base"]);
        assert_eq!(item["status"], single["status"]);
        assert_eq!(item["batch_status"], single["batch_status"]);
        assert_eq!(item["tx_hash"], single["tx_hash"]);
        assert_eq!(item["created_at"], single["created_at"]);
    }

    // Explicitly check confirmed_at and rejected batch_status.
    let by_id = |target: i64| items.iter().find(|it| it["id"].as_i64() == Some(target)).unwrap();
    assert!(by_id(ids[0])["tx_hash"].is_null());
    assert!(by_id(ids[0])["confirmed_at"].is_null());
    assert_eq!(by_id(ids[1])["batch_status"], "batched");
    assert!(by_id(ids[1])["confirmed_at"].is_null());
    assert_eq!(by_id(ids[2])["batch_status"], "confirmed");
    assert_eq!(by_id(ids[2])["tx_hash"], "0x2222");
    assert_eq!(by_id(ids[2])["confirmed_at"], T_BASE + 60);
    assert_eq!(by_id(ids[3])["batch_status"], "rejected");
    assert_eq!(by_id(ids[3])["status"], "failed");
    assert_eq!(by_id(ids[3])["tx_hash"], "0x3333");
}

#[tokio::test]
async fn explain_query_plan_uses_indexes_and_no_temp_sort() {
    let db = temp_db("eqp");
    let state = test_state(&db, T_BASE).await;

    let cases: &[(bool, bool, &str)] = &[
        (false, false, "all_first_page"),
        (false, true, "all_keyset_page"),
        (true, false, "asset_first_page"),
        (true, true, "asset_keyset_page"),
    ];

    for &(has_asset, has_before, label) in cases {
        let sql = format!("EXPLAIN QUERY PLAN {}", claim_history_sql(has_asset, has_before));
        let mut q = sqlx::query(&sql);
        if has_asset {
            q = q.bind("ckb");
        }
        if has_before {
            q = q.bind(100_i64);
        }
        q = q.bind(21_i64);

        let rows = q.fetch_all(&state.pool).await.unwrap();
        let details: Vec<String> = rows.iter().map(|r| r.get::<String, _>(3)).collect();
        let joined = details.join(" | ");
        println!("EQP [{label}]: {joined}");

        assert!(
            !joined.contains("USE TEMP B-TREE"),
            "{label} should not require temp B-tree sort: {joined}"
        );
        if has_asset {
            assert!(
                joined.contains("USING INDEX idx_claims_asset_id"),
                "{label} must use idx_claims_asset_id: {joined}"
            );
            assert!(
                !joined.contains("SCAN c"),
                "{label} must not scan claims table: {joined}"
            );
        } else if has_before {
            assert!(
                joined.contains("SEARCH c USING INTEGER PRIMARY KEY"),
                "{label} must use primary key range search: {joined}"
            );
        }
    }
}
