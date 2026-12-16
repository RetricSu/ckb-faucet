//! Optional internal, aggregate-only HTTP snapshot. Never mounted on the intake router.
use axum::{routing::get, Json, Router};
use faucet::{
    config::FaucetConfig,
    inventory::{snapshot_wallet, InventoryQuery},
    pudge_cwbtc::PudgeRealEngine,
    Asset,
};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

type Cache = Arc<RwLock<Value>>;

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

async fn refresh(pool: SqlitePool, mut query: InventoryQuery, cache: Cache) {
    let asset = query.asset.as_str();
    loop {
        query.read_at_unix = now();
        let summary = match snapshot_wallet(&pool, query.clone()).await {
            Ok(r) => {
                let plain: u64 = r.available_cells.iter()
                    .filter(|c| c.token_base.is_none()).map(|c| c.capacity_shannons).sum();
                json!({
                    "updated_at": r.read_at_unix,
                    "available_capacity_shannons": r.available_capacity_shannons,
                    "available_plain_shannons": plain,
                    "available_token_base": r.available_token_base.to_string(),
                    "available_cells": r.available_cells.len(),
                    "unconfirmed_cells": r.unconfirmed_cells,
                    "in_flight_cells": r.in_flight_cells,
                    "max_fundable_queued_claims": r.max_fundable_queued_claims
                })
            }
            Err(_) => {
                tracing::warn!(asset, "inventory refresh failed");
                Value::Null
            }
        };
        cache.write().await["wallets"][asset] = summary;
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

pub async fn start(cfg: &FaucetConfig, engine: &PudgeRealEngine, pool: SqlitePool)
    -> Result<(), std::io::Error>
{
    let Ok(addr) = std::env::var("FAUCET_STATS_ADDR") else { return Ok(()); };
    if addr.trim().is_empty() { return Ok(()); }
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    let cache = Arc::new(RwLock::new(json!({
        "version": 1, "sender_enabled": cfg.sender_on, "queue": null, "wallets": {}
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
    let cw = cfg.cwbtc_pudge_config();
    for (asset, lock, address) in engine.inventory_locks() {
        let options = if matches!(asset, Asset::Ckb) { &cfg.pudge } else { &cw };
        let query = InventoryQuery {
            rpc: options.rpc.clone(),
            indexer: options.indexer.clone(),
            asset,
            lock,
            wallet_address: address,
            min_confirmations: options.min_confirmations,
            max_fee_shannons: options.max_fee_shannons,
            max_recipients: cfg.sender.max_recipients,
            read_at_unix: now(),
        };
        tokio::spawn(refresh(pool.clone(), query, cache.clone()));
    }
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
