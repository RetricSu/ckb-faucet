//! Optional internal, aggregate-only HTTP snapshot. Never mounted on the intake router.
use axum::{routing::get, Json, Router};
use faucet::config::FaucetConfig;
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

pub async fn start(cfg: &FaucetConfig, pool: SqlitePool)
    -> Result<(), std::io::Error>
{
    let Ok(addr) = std::env::var("FAUCET_STATS_ADDR") else { return Ok(()); };
    if addr.trim().is_empty() { return Ok(()); }
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    let cache = Arc::new(RwLock::new(json!({
        "version": 1, "sender_enabled": cfg.sender_on, "queue": null
    })));
    let read = cache.clone();
    let app = Router::new().route("/api/stats", get(move || {
        let read = read.clone();
        async move {
            let snapshot = read.read().await.clone();
            ([(axum::http::header::CACHE_CONTROL, "no-store")], Json(snapshot))
        }
    }));
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            tracing::error!(%error, "stats listener stopped");
        }
    });
    tokio::spawn(async move {
        loop {
            let result = queue(&pool).await.unwrap_or(Value::Null);
            cache.write().await["queue"] = result;
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
