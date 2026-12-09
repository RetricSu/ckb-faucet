//! HTTP layer. The request source is always the connection peer IP
//! (`ConnectInfo`); caller-supplied forwarding headers are intentionally not
//! trusted in this version (docs/architecture.md §3, default policy).

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::{get_claim, submit_claim, ClaimRow, FaucetState, NewClaim, SubmitError};

#[derive(Debug, Deserialize)]
pub struct ClaimRequest {
    pub asset: String,
    pub address: String,
    pub amount: serde_json::Value,
    pub request_id: String,
}

pub fn router(state: Arc<FaucetState>) -> Router {
    Router::new()
        .route("/api/claims", post(submit_claim_handler))
        .route("/api/claims/{id}", get(get_claim_handler))
        .with_state(state)
}

fn error_response(err: &SubmitError) -> Response {
    let (status, code) = match err {
        SubmitError::InvalidAsset(_)
        | SubmitError::InvalidAddress(_)
        | SubmitError::InvalidAmount(_)
        | SubmitError::InvalidRequestId(_) => (StatusCode::BAD_REQUEST, "invalid_request"),
        SubmitError::Conflict => (StatusCode::CONFLICT, "request_conflict"),
        SubmitError::QuotaExceeded(_) => (StatusCode::TOO_MANY_REQUESTS, "quota_exceeded"),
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

async fn submit_claim_handler(
    State(state): State<Arc<FaucetState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<ClaimRequest>,
) -> Response {
    let claim = match NewClaim::validate(
        &body.asset,
        &body.address,
        &body.amount,
        &body.request_id,
    ) {
        Ok(c) => c,
        Err(e) => return error_response(&e),
    };
    match submit_claim(&state, peer.ip(), claim).await {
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

async fn get_claim_handler(
    State(state): State<Arc<FaucetState>>,
    Path(id): Path<i64>,
) -> Response {
    match get_claim(&state, id).await {
        Ok(Some(row)) => (StatusCode::OK, Json(claim_json(&row))).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not_found", "detail": format!("no claim with id {id}") })),
        )
            .into_response(),
        Err(e) => error_response(&e),
    }
}

fn claim_json(row: &ClaimRow) -> serde_json::Value {
    // amount is reported in API units (CKB units / whole cWBTC) as the exact
    // integer it was submitted in; amount_base holds the stored integer form.
    let amount = if row.asset == "cwbtc" {
        row.amount_base / crate::CWBTC_BASE_UNIT
    } else {
        row.amount_base
    };
    json!({
        "id": row.id,
        "asset": row.asset,
        "address": row.address,
        "amount": amount,
        "amount_base": row.amount_base,
        "status": row.status,
        "request_id": row.request_id,
        "source_ip": row.source_ip,
        "created_at": row.created_at,
    })
}
