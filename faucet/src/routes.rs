//! Claim quotas use the socket peer unless a fixed proxy chain is explicitly configured.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::static_files;
use crate::{get_claim, submit_claim, ClaimRow, FaucetState, NewClaim, SubmitError};

/// Batch fields exposed by GET /api/claims/{id}: the shared mock tx hash, the
/// stored status, and the terminal-rejection marker + preserved reason
/// (migration 0003; rejected_at IS NOT NULL means a definite rejection or
/// input conflict, displayed as batch_status "rejected").
type BatchInfo = (String, String, Option<i64>, Option<String>);

#[derive(Debug, Deserialize)]
pub struct ClaimRequest {
    pub asset: String,
    pub address: String,
    pub amount: serde_json::Value,
    pub request_id: String,
}

#[derive(Clone, Copy)]
struct ProxyHops(u8);

pub fn router(state: Arc<FaucetState>) -> Router {
    router_with_proxy_hops(state, 0)
}

/// Nonzero hops require an enforced, fixed-length proxy path to this service.
pub fn router_with_proxy_hops(state: Arc<FaucetState>, hops: u8) -> Router {
    // Static claim page (architecture §7 stage 2, same-origin dual tabs):
    // `static_files` owns the `/` HTML/CSS/JS routes; this module keeps the API.
    Router::new()
        .route("/api/claims", post(submit_claim_handler))
        .route_layer(Extension(ProxyHops(hops)))
        .route("/api/claims/{id}", get(get_claim_handler))
        .route("/api/config", get(get_config_handler))
        .route("/healthz", get(healthz_handler))
        .with_state(state)
        .merge(static_files::router())
}

/// Liveness probe (docs/architecture.md §7: distinguish process up from able
/// to disburse). Touches neither SQLite, wallet nor node, triggers no
/// disbursement, and exposes no inventory or internal data. Readiness is
/// intentionally not implemented here.
async fn healthz_handler() -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

fn error_response(err: &SubmitError) -> Response {
    let (status, code) = match err {
        SubmitError::InvalidAsset(_)
        | SubmitError::InvalidAddress(_)
        | SubmitError::InvalidAmount(_)
        | SubmitError::InvalidRequestId(_) => (StatusCode::BAD_REQUEST, "invalid_request"),
        SubmitError::Conflict => (StatusCode::CONFLICT, "request_conflict"),
        SubmitError::QuotaExceeded(_) => (StatusCode::TOO_MANY_REQUESTS, "quota_exceeded"),
        SubmitError::AssetUnavailable(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "asset_unavailable",
        ),
        SubmitError::Internal(e) => {
            tracing_or_log(e);
            (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    };
    let body = json!({ "error": code, "detail": err.to_string() });
    (status, Json(body)).into_response()
}

fn tracing_or_log(e: &sqlx::Error) {
    eprintln!("faucet internal error: {e}");
}

/// Each trusted proxy appends its peer. Ignore any user-supplied prefix.
/// Reject ambiguous duplicate fields and malformed or incomplete trusted suffixes.
fn client_ip(peer: IpAddr, headers: &HeaderMap, hops: u8) -> Option<IpAddr> {
    if hops == 0 {
        return Some(peer);
    }
    let values = headers.get_all("x-forwarded-for");
    let mut fields = values.iter();
    let field = fields.next()?.to_str().ok()?;
    if fields.next().is_some() {
        return None;
    }
    let mut chain = field.rsplit(',');
    let mut ip = peer;
    for _ in 0..hops {
        let entry = chain.next()?.trim();
        ip = entry.parse::<IpAddr>().ok().or_else(|| {
            // ALB can optionally preserve ports as IPv4:port or [IPv6]:port.
            entry.parse::<SocketAddr>().ok().map(|addr| addr.ip())
        })?;
    }
    Some(ip.to_canonical())
}

async fn submit_claim_handler(
    State(state): State<Arc<FaucetState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(ProxyHops(hops)): Extension<ProxyHops>,
    headers: HeaderMap,
    Json(body): Json<ClaimRequest>,
) -> Response {
    let Some(ip) = client_ip(peer.ip(), &headers, hops) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_request", "detail": "missing or invalid X-Forwarded-For"})),
        ).into_response();
    };
    let claim = match NewClaim::validate(
        &body.asset,
        &body.address,
        &body.amount,
        &body.request_id,
    ) {
        Ok(c) => c,
        Err(e) => return error_response(&e),
    };
    match submit_claim(&state, ip, claim).await {
        Ok((row, deduped)) => {
            let body = json!({
                "id": row.id,
                "status": row.status,
                "deduped": deduped,
            });
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(e) => error_response(&e),
    }
}

async fn get_config_handler(State(state): State<Arc<FaucetState>>) -> Response {
    // Mode disclosure for the claim page: the mock keeps its local-mock
    // wording everywhere; real mode only labels actually confirmed CKB
    // transactions as the real Pudge network.
    let explorer = if state.mode == crate::ServiceMode::PudgeReal {
        Some("https://testnet.explorer.nervos.org")
    } else {
        None
    };
    let assets: &[&str] = if state.mode == crate::ServiceMode::PudgeReal && !state.cwbtc_real {
        &["ckb"]
    } else {
        &["ckb", "cwbtc"]
    };
    (
        StatusCode::OK,
        Json(json!({
            "mode": state.mode.as_str(),
            "network": state.mode.network_label(),
            "explorer": explorer,
            "assets": assets,
        })),
    )
        .into_response()
}

async fn get_claim_handler(
    State(state): State<Arc<FaucetState>>,
    Path(id): Path<i64>,
) -> Response {
    match get_claim(&state, id).await {
        Ok(Some(row)) => {
            // For batched claims, expose the shared batch tx hash (the whole
            // batch shares one mock transaction; architecture §6). source_ip
            // stays private to the library. A terminally rejected batch
            // (definite rejection / input conflict) surfaces as batch_status
            // "rejected" with the preserved reason.
            let batch: Result<Option<BatchInfo>, sqlx::Error> = match row.batch_id {
                Some(batch_id) => sqlx::query_as(
                    "SELECT tx_hash, status, rejected_at, rejection_reason FROM batches WHERE id = ?",
                )
                .bind(batch_id)
                .fetch_optional(&state.pool)
                .await,
                None => Ok(None),
            };
            let batch = match batch {
                Ok(b) => b,
                Err(e) => return error_response(&SubmitError::Internal(e)),
            };
            (StatusCode::OK, Json(claim_json(&row, batch.as_ref()))).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not_found", "detail": format!("no claim with id {id}") })),
        )
            .into_response(),
        Err(e) => error_response(&e),
    }
}

fn claim_json(row: &ClaimRow, batch: Option<&BatchInfo>) -> serde_json::Value {
    // amount is reported in API units (CKB units / whole cWBTC) as the exact
    // integer it was submitted in; amount_base holds the stored integer form.
    let amount = if row.asset == "cwbtc" {
        row.amount_base / crate::CWBTC_BASE_UNIT
    } else {
        row.amount_base
    };
    let (tx_hash, batch_status, rejection_reason) = match batch {
        Some((hash, status, rejected_at, reason)) => {
            // rejected_at IS NOT NULL marks a terminal definite rejection;
            // the stored status keeps its pre-rejection value as evidence.
            let shown = if rejected_at.is_some() { "rejected".to_string() } else { status.clone() };
            (Some(hash.clone()), Some(shown), reason.clone())
        }
        None => (None, None, None),
    };
    json!({
        "id": row.id,
        "asset": row.asset,
        "address": row.address,
        "amount": amount,
        "amount_base": row.amount_base,
        "status": row.status,
        "request_id": row.request_id,
        "created_at": row.created_at,
        "batch_id": row.batch_id,
        "tx_hash": tx_hash,
        "batch_status": batch_status,
        "rejection_reason": rejection_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{header, HeaderValue, Request};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tower::ServiceExt;

    #[test]
    fn proxy_chain_uses_only_the_configured_suffix() {
        let peer: IpAddr = "192.0.2.1".parse().unwrap();
        let mut headers = HeaderMap::new();
        assert_eq!(client_ip(peer, &headers, 1), None);
        let name = "x-forwarded-for";
        headers.insert(name, HeaderValue::from_static("spoof, 203.0.113.7, [2001:db8::1]:443"));
        assert_eq!(client_ip(peer, &headers, 0), Some(peer));
        assert_eq!(client_ip(peer, &headers, 1).unwrap().to_string(), "2001:db8::1");
        assert_eq!(client_ip(peer, &headers, 2).unwrap().to_string(), "203.0.113.7");
        assert_eq!(client_ip(peer, &headers, 3), None);
        headers.insert(name, HeaderValue::from_static("::ffff:203.0.113.7, 192.0.2.1:80"));
        assert_eq!(client_ip(peer, &headers, 2).unwrap().to_string(), "203.0.113.7");
        headers.append(name, HeaderValue::from_static("192.0.2.2"));
        assert_eq!(client_ip(peer, &headers, 1), None);
        for bad in ["192.0.2.2", ",192.0.2.2", "203.0.113.1, invalid"] {
            headers.insert(name, HeaderValue::from_static(bad));
            assert_eq!(client_ip(peer, &headers, 2), None);
        }
    }

    #[tokio::test]
    async fn healthz_returns_fixed_ok_without_touching_sqlite() {
        // Lazy pool opens no connection unless queried; after_connect also
        // catches a transient borrow that was immediately closed again.
        let connected = Arc::new(AtomicBool::new(false));
        let connected_cb = connected.clone();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .after_connect(move |_, _| {
                let connected = connected_cb.clone();
                Box::pin(async move {
                    connected.store(true, Ordering::SeqCst);
                    Ok(())
                })
            })
            .connect_lazy_with(
                sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"),
            );
        let state = Arc::new(FaucetState {
            pool,
            now: Arc::new(|| 0),
            quotas: crate::QuotaConfig::default(),
            mode: crate::ServiceMode::PudgeReal,
            cwbtc_real: false,
        });
        let app = router(state.clone());

        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE),
            Some(&HeaderValue::from_static("application/json"))
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), br#"{"status":"ok"}"#);
        assert_eq!(state.pool.size(), 0, "liveness probe must not touch SQLite");
        assert!(
            !connected.load(Ordering::SeqCst),
            "liveness probe must never open a SQLite connection"
        );
    }
}
