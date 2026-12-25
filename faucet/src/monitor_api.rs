//! Optional cached queue statistics on the existing HTTP router.
use axum::{middleware, routing::get, Json, Router};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

async fn queue(pool: &SqlitePool) -> Result<Value, sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, String, i64, i64)>(
        "SELECT asset, status, COUNT(*), MIN(created_at) FROM claims
         WHERE status IN ('queued','batched','broadcast') GROUP BY asset,status",
    )
    .fetch_all(pool)
    .await?;
    let mut counts = json!({});
    for asset in ["ckb", "cwbtc"] {
        for state in ["queued", "batched", "broadcast"] {
            counts[asset][state] = json!({"count": 0, "oldest_at": 0});
        }
    }
    for (asset, state, count, oldest) in rows {
        if counts.get(asset.as_str()).is_some() {
            counts[asset.as_str()][state.as_str()] = json!({"count": count, "oldest_at": oldest});
        }
    }
    Ok(json!({"updated_at": now(), "claims": counts}))
}

pub fn attach(app: Router, pool: SqlitePool, enabled: bool, hops: u8) -> Router {
    if !enabled {
        return app;
    }
    let cache = Arc::new(RwLock::new(json!({
        "version": 1, "queue": null
    })));
    let read = cache.clone();
    // Build a sub-router with its own logging/security-header layer so merging
    // never double-applies the middleware to routes already in `app`.
    let stats = Router::new()
        .route("/api/stats", get(move || {
            let read = read.clone();
            async move {
                let snapshot = read.read().await.clone();
                ([(axum::http::header::CACHE_CONTROL, "no-store")], Json(snapshot))
            }
        }))
        .layer(middleware::from_fn(move |req, next| {
            faucet::routes::log_http_request(hops, req, next)
        }));
    let app = app.merge(stats);
    tokio::spawn(async move {
        loop {
            let result = queue(&pool).await.unwrap_or(Value::Null);
            cache.write().await["queue"] = result;
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    });
    app
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn shared_router_is_opt_in() {
        let config = |flag: Option<&str>| {
            faucet::config::FaucetConfig::from_sources(vec![], &|key| match key {
                "FAUCET_DB" => Some("/tmp/test.db".into()),
                "FAUCET_PUDGE_SECRETS" => Some("/run/secrets/test.json".into()),
                "FAUCET_STATS_ENABLED" => flag.map(String::from),
                _ => None,
            })
        };
        assert!(!config(None).unwrap().stats_enabled);
        assert!(!config(Some("false")).unwrap().stats_enabled);
        assert!(config(Some("true")).unwrap().stats_enabled);
        assert!(config(Some("invalid")).is_err());

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE claims(asset TEXT,status TEXT,created_at INTEGER)")
            .execute(&pool).await.unwrap();
        let state = Arc::new(faucet::FaucetState {
            pool: pool.clone(),
            now: Arc::new(|| 0),
            quotas: faucet::QuotaConfig::default(),
            mode: faucet::ServiceMode::PudgeReal,
            cwbtc_real: true,
        });
        for enabled in [false, true] {
            let app = attach(faucet::routes::router(state.clone()), pool.clone(), enabled, 0);
            let get = |path: &'static str| Request::builder().uri(path).body(Body::empty()).unwrap();
            let health = app.clone().oneshot(get("/healthz")).await.unwrap();
            assert_eq!(health.status(), 200);
            let stats = app.oneshot(get("/api/stats")).await.unwrap();
            if enabled {
                assert_eq!(stats.status(), 200);
                assert_eq!(stats.headers()["cache-control"], "no-store");
                // Proves the route passes through shared access/security middleware.
                assert_eq!(stats.headers()["x-content-type-options"], "nosniff");
            } else {
                assert_eq!(stats.status(), 404);
            }
        }
    }

    #[tokio::test]
    async fn aggregates_active_claims_only() {
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE claims(asset TEXT,status TEXT,created_at INTEGER)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO claims VALUES ('ckb','queued',5),('ckb','queued',3),
            ('ckb','confirmed',1),('cwbtc','broadcast',2)").execute(&db).await.unwrap();
        let result = queue(&db).await.unwrap();
        let data = &result["claims"];
        assert_eq!(data["ckb"]["queued"], json!({"count":2,"oldest_at":3}));
        assert_eq!(data["cwbtc"]["broadcast"]["count"], 1);
        assert_eq!(data["cwbtc"]["queued"]["count"], 0);
        assert!(data["ckb"].get("confirmed").is_none());
    }
}
