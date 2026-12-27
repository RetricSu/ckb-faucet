//! Claim quotas use the socket peer unless a fixed proxy chain is explicitly configured.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use axum::extract::rejection::QueryRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::json;
use tracing::{debug, error, info};

use crate::static_files;
use crate::{
    get_claim, list_claim_history, submit_claim, Asset, ClaimRow, FaucetState, HistoryRow,
    NewClaim, SubmitError,
};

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

#[derive(Debug, Deserialize)]
struct HistoryQueryRaw {
    limit: Option<String>,
    before: Option<String>,
    asset: Option<String>,
}

const HISTORY_DEFAULT_LIMIT: u32 = 20;
const HISTORY_MAX_LIMIT: u32 = 50;
/// Claim payloads are tiny (address <=120B, request_id <=128B): cap bodies at
/// 16 KiB instead of axum's 2 MiB default to reject junk bodies early.
const MAX_CLAIM_BODY_BYTES: usize = 16 * 1024;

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
        .route(
            "/api/claims",
            post(submit_claim_handler).layer(DefaultBodyLimit::max(MAX_CLAIM_BODY_BYTES)),
        )
        .route_layer(Extension(ProxyHops(hops)))
        .route("/claim_events", post(legacy_claim_handler))
        .route("/api/claims/history", get(list_claim_history_handler))
        .route("/api/claims/{id}", get(get_claim_handler))
        .route("/api/config", get(get_config_handler))
        .route("/healthz", get(healthz_handler))
        .with_state(state)
        .merge(static_files::router())
        .layer(middleware::from_fn(move |req, next| {
            log_http_request(hops, req, next)
        }))
}

/// Escape control characters (preventing newline/ANSI log injection) and bound
/// logged length for user-controlled fields.
fn sanitize_log_field(input: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_chars));
    let mut count = 0usize;
    for ch in input.chars() {
        if count >= max_chars {
            out.push_str("...");
            break;
        }
        if ch.is_control() {
            for esc in ch.escape_default() {
                out.push(esc);
            }
        } else {
            out.push(ch);
        }
        count += 1;
    }
    out
}

fn is_low_noise_path(path: &str) -> bool {
    matches!(
        path,
        "/healthz"
            | "/app.css"
            | "/app.js"
            | "/favicon.ico"
            | "/api/claims/history"
            | "/api/stats"
    ) || path.starts_with("/assets/")
        || path.starts_with("/api/claims/")
}

/// Access logging + baseline security headers + explicit no-store on dynamic
/// endpoints. Also applied to `/api/stats` by `monitor_api::attach` (public so
/// the binary's optional monitor module shares the exact same policy).
pub async fn log_http_request(hops: u8, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let raw_path = req.uri().path().to_string();
    let path = sanitize_log_field(&raw_path, 256);
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().to_canonical());
    let resolved_ip = peer_ip.and_then(|peer| client_ip(peer, req.headers(), hops));
    let start = Instant::now();

    let mut resp = next.run(req).await;

    {
        let headers = resp.headers_mut();
        headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
        headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
        headers.insert(
            "referrer-policy",
            HeaderValue::from_static("strict-origin-when-cross-origin"),
        );
        if raw_path.starts_with("/api/")
            || matches!(raw_path.as_str(), "/healthz" | "/claim_events")
        {
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        }
    }

    let status = resp.status().as_u16();
    let latency_ms = start.elapsed().as_millis() as u64;
    let peer_str = peer_ip
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "-".to_string());
    let client_str = resolved_ip
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "-".to_string());

    if status >= 500 {
        error!(
            method = %method,
            path = %path,
            status,
            latency_ms,
            peer_ip = %peer_str,
            client_ip = %client_str,
            "http request"
        );
    } else if status >= 400 && !is_low_noise_path(&raw_path) {
        // One bounded INFO line per non-low-noise 4xx (no WARN storm on
        // validation failures, quota 429s or internet 404 scans). Detailed
        // rejection reasons live in handler debug! logs.
        info!(
            method = %method,
            path = %path,
            status,
            latency_ms,
            peer_ip = %peer_str,
            client_ip = %client_str,
            "http request"
        );
    } else if is_low_noise_path(&raw_path) {
        debug!(
            method = %method,
            path = %path,
            status,
            latency_ms,
            peer_ip = %peer_str,
            "http request"
        );
    } else {
        info!(
            method = %method,
            path = %path,
            status,
            latency_ms,
            peer_ip = %peer_str,
            client_ip = %client_str,
            "http request"
        );
    }

    resp
}

/// Liveness probe (docs/architecture.md §7: distinguish process up from able
/// to disburse). Touches neither SQLite, wallet nor node, triggers no
/// disbursement, and exposes no inventory or internal data. Readiness is
/// intentionally not implemented here.
async fn healthz_handler() -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

async fn legacy_claim_handler() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::GONE,
        Json(json!({
            "error": "legacy_api_retired",
            "detail": "This faucet API has been retired. If you use offckb, upgrade to a version that supports the new faucet API."
        })),
    )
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
            error!(error = %e, "faucet internal error");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    };
    let body = json!({
        "error": code,
        "detail": match err {
            // Never echo raw sqlx error strings (lock/constraint/pool internals)
            // to unauthenticated callers; they are already in server error! logs.
            SubmitError::Internal(_) => "internal error".to_string(),
            _ => sanitize_log_field(&err.to_string(), 256),
        },
    });
    (status, Json(body)).into_response()
}

/// Each trusted proxy appends its peer. Ignore any user-supplied prefix.
/// Reject ambiguous duplicate fields and malformed or incomplete trusted suffixes.
fn client_ip(peer: IpAddr, headers: &HeaderMap, hops: u8) -> Option<IpAddr> {
    if hops == 0 {
        return Some(peer.to_canonical());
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
        debug!(
            peer_ip = %peer.ip().to_canonical(),
            proxy_hops = hops,
            "claim rejected: missing or invalid X-Forwarded-For"
        );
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
        Err(e) => {
            debug!(
                client_ip = %ip,
                asset = %sanitize_log_field(&body.asset, 32),
                address = %sanitize_log_field(&body.address, 128),
                request_id = %sanitize_log_field(&body.request_id, 128),
                error = %sanitize_log_field(&e.to_string(), 256),
                "claim validation failed"
            );
            return error_response(&e);
        }
    };
    match submit_claim(&state, ip, claim).await {
        Ok((row, deduped)) => {
            info!(
                claim_id = row.id,
                asset = %row.asset,
                address = %row.address,
                amount_base = row.amount_base,
                request_id = %sanitize_log_field(&row.request_id, 128),
                client_ip = %ip,
                status = %row.status,
                deduped,
                "claim accepted"
            );
            let body = json!({
                "id": row.id,
                "status": row.status,
                "deduped": deduped,
            });
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(e) => {
            if !matches!(e, SubmitError::Internal(_)) {
                debug!(
                    client_ip = %ip,
                    asset = %sanitize_log_field(&body.asset, 32),
                    address = %sanitize_log_field(&body.address, 128),
                    request_id = %sanitize_log_field(&body.request_id, 128),
                    error = %sanitize_log_field(&e.to_string(), 256),
                    "claim rejected"
                );
            }
            error_response(&e)
        }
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

fn bad_request(detail: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "invalid_request", "detail": detail.into() })),
    )
        .into_response()
}

fn display_amount(asset: &str, amount_base: i64) -> i64 {
    if asset == "cwbtc" {
        amount_base / crate::CWBTC_BASE_UNIT
    } else {
        amount_base
    }
}

fn display_batch_status(status: &str, rejected_at: Option<i64>) -> String {
    if rejected_at.is_some() {
        "rejected".to_string()
    } else {
        status.to_string()
    }
}

async fn list_claim_history_handler(
    State(state): State<Arc<FaucetState>>,
    query: Result<Query<HistoryQueryRaw>, QueryRejection>,
) -> Response {
    let Query(params) = match query {
        Ok(q) => q,
        Err(e) => return bad_request(format!("invalid query string: {e}")),
    };

    let limit = match params.limit {
        None => HISTORY_DEFAULT_LIMIT,
        Some(raw) => match raw.parse::<u64>() {
            Ok(n) if n >= 1 => n.min(u64::from(HISTORY_MAX_LIMIT)) as u32,
            _ => return bad_request("limit must be a positive integer"),
        },
    };

    let before = match params.before {
        None => None,
        Some(raw) => match raw.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => return bad_request("before must be an integer"),
        },
    };

    let asset = match params.asset {
        None => None,
        Some(raw) => match Asset::parse(&raw) {
            Ok(a) => Some(a),
            Err(e) => return error_response(&e),
        },
    };

    let mut rows = match list_claim_history(&state, asset, before, limit + 1).await {
        Ok(rows) => rows,
        Err(e) => return error_response(&e),
    };

    let has_more = rows.len() > limit as usize;
    if has_more {
        rows.truncate(limit as usize);
    }
    let next_before = if has_more {
        rows.last().map(|r| r.id)
    } else {
        None
    };

    let items: Vec<serde_json::Value> = rows.iter().map(history_item_json).collect();
    (
        StatusCode::OK,
        Json(json!({
            "items": items,
            "next_before": next_before,
        })),
    )
        .into_response()
}

fn history_item_json(row: &HistoryRow) -> serde_json::Value {
    let amount = display_amount(&row.asset, row.amount_base);
    let batch_status = row
        .batch_status
        .as_deref()
        .map(|s| display_batch_status(s, row.rejected_at));
    json!({
        "id": row.id,
        "asset": row.asset,
        "address": row.address,
        "amount": amount,
        "amount_base": row.amount_base,
        "status": row.status,
        "batch_status": batch_status,
        "tx_hash": row.tx_hash,
        "created_at": row.created_at,
        "confirmed_at": row.confirmed_at,
    })
}

fn claim_json(row: &ClaimRow, batch: Option<&BatchInfo>) -> serde_json::Value {
    // amount is reported in API units (CKB units / whole cWBTC) as the exact
    // integer it was submitted in; amount_base holds the stored integer form.
    let amount = display_amount(&row.asset, row.amount_base);
    let (tx_hash, batch_status, rejection_reason) = match batch {
        Some((hash, status, rejected_at, reason)) => {
            // rejected_at IS NOT NULL marks a terminal definite rejection;
            // the stored status keeps its pre-rejection value as evidence.
            let shown = display_batch_status(status, *rejected_at);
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

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<std::sync::Mutex<Vec<u8>>>);

    struct BufWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuf {
        type Writer = BufWriter;
        fn make_writer(&'a self) -> Self::Writer {
            BufWriter(self.0.clone())
        }
    }

    fn log_dispatch(filter: &str, buf: SharedBuf) -> tracing::Dispatch {
        // With a single registered dispatch, callsite registration uses the
        // current thread's default, which can be a no-op in other tests. Keep
        // a no-op dispatch registered so the cache considers every subscriber.
        static NOOP_DISPATCH: std::sync::LazyLock<tracing::Dispatch> =
            std::sync::LazyLock::new(|| {
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new())
            });
        std::sync::LazyLock::force(&NOOP_DISPATCH);
        tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
                .with_writer(buf)
                .finish(),
        )
    }

    #[tokio::test]
    async fn http_request_logging_records_status_ips_and_skips_healthz_at_info() {
        use tracing::instrument::WithSubscriber;

        let buf = SharedBuf::default();
        let subscriber = log_dispatch("faucet=info", buf.clone());

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy_with(sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"));
        let state = Arc::new(FaucetState {
            pool,
            now: Arc::new(|| 0),
            quotas: crate::QuotaConfig::default(),
            mode: crate::ServiceMode::PudgeReal,
            cwbtc_real: false,
        });
        let app = router_with_proxy_hops(state, 1);

        async {
            // 1. /healthz should not be logged at INFO level.
            let resp = app
                .clone()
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

            // 2. Normal request with ConnectInfo + X-Forwarded-For logs peer_ip and client_ip at INFO.
            let mut req = Request::builder()
                .method("GET")
                .uri("/api/config")
                .header("x-forwarded-for", "198.51.100.42")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 45678))));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);

            // 3. 404 request logs once at INFO (not WARN).
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/does-not-exist")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }
        .with_subscriber(subscriber)
        .await;

        let output = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            !output.contains("path=/healthz"),
            "/healthz should be filtered out at INFO: {output}"
        );
        assert!(
            output.contains("INFO")
                && output.contains("method=GET")
                && output.contains("path=/api/config")
                && output.contains("status=200")
                && output.contains("peer_ip=127.0.0.1")
                && output.contains("client_ip=198.51.100.42"),
            "missing expected INFO access log fields: {output}"
        );
        assert!(
            output.contains("INFO")
                && output.contains("path=/does-not-exist")
                && output.contains("status=404"),
            "missing expected INFO 404 access log: {output}"
        );
        assert!(!output.contains("WARN"), "no 4xx WARN logs expected: {output}");
    }

    #[test]
    fn sanitize_log_field_escapes_control_chars_and_bounds_length() {
        assert_eq!(
            sanitize_log_field("ok\nFAKE INFO line\r\x1b[31m", 64),
            r"ok\nFAKE INFO line\r\u{1b}[31m"
        );
        assert_eq!(sanitize_log_field("abcdefghij", 5), "abcde...");
    }

    fn temp_db_path(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!(
                "faucet-routes-{tag}-{}-{}.db",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .to_string_lossy()
            .into_owned()
    }

    fn cleanup_db_files(db: &str) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{db}{suffix}"));
        }
    }

    async fn test_file_state(tag: &str, quotas: crate::QuotaConfig) -> (Arc<FaucetState>, String) {
        let db = temp_db_path(tag);
        let pool = crate::connect(&db).await.unwrap();
        let state = Arc::new(FaucetState {
            pool,
            now: Arc::new(|| 1_800_000_000),
            quotas,
            mode: crate::ServiceMode::PudgeReal,
            cwbtc_real: true,
        });
        (state, db)
    }

    #[tokio::test]
    async fn legacy_offckb_claim_returns_upgrade_error_without_creating_a_claim() {
        let (state, db) = test_file_state("legacy-claim", crate::QuotaConfig::default()).await;
        let app = router(state.clone());
        let address = crate::address::LockScript::short_address(&[0x42; 20]);
        let body = json!({ "claim_event": { "address_hash": address, "amount": "10000" } });
        let response = app
            .clone()
            .oneshot(
                Request::post("/claim_events")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::GONE);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"], "legacy_api_retired");
        assert!(error["detail"]
            .as_str()
            .unwrap()
            .contains("offckb, upgrade"));

        let response = app
            .oneshot(Request::get("/claim_events").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM claims")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        state.pool.close().await;
        cleanup_db_files(&db);
    }

    async fn post_claim_from(app: &Router, peer: IpAddr, body: serde_json::Value) -> axum::response::Response {
        let req = Request::builder()
            .method("POST")
            .uri("/api/claims")
            .header(header::CONTENT_TYPE, "application/json")
            .extension(ConnectInfo(SocketAddr::new(peer, 12345)))
            .body(Body::from(body.to_string()))
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    }

    fn ckb_body(addr: &str, req_id: &str) -> serde_json::Value {
        json!({"asset": "ckb", "address": addr, "amount": 10_000, "request_id": req_id})
    }

    #[test]
    fn quota_ip_key_canonicalizes_ipv4_and_groups_ipv6_slash64() {
        assert_eq!(crate::quota_ip_key("203.0.113.9".parse().unwrap()), "203.0.113.9");
        assert_eq!(
            crate::quota_ip_key("::ffff:203.0.113.9".parse().unwrap()),
            "203.0.113.9"
        );
        assert_eq!(
            crate::quota_ip_key("2001:db8:abcd:1234:dead:beef:1:2".parse().unwrap()),
            "2001:db8:abcd:1234::"
        );
        assert_ne!(
            crate::quota_ip_key("2001:db8:abcd:1234::1".parse().unwrap()),
            crate::quota_ip_key("2001:db8:abcd:1235::1".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn ipv6_slash64_shares_ip_quota_in_http_handler() {
        let quotas = crate::QuotaConfig {
            ckb_ip_24h: 10_000,
            ..crate::QuotaConfig::default()
        };
        let (state, db) = test_file_state("ipv6-quota", quotas).await;
        let app = router(state.clone());
        let a = crate::address::LockScript::short_address(&[0x31; 20]);
        let b = crate::address::LockScript::short_address(&[0x32; 20]);

        let r1 = post_claim_from(&app, "2001:db8:1111:2222::1".parse().unwrap(), ckb_body(&a, "v6-1")).await;
        assert_eq!(r1.status(), StatusCode::OK);
        // Same /64, different interface ID and different recipient address -> still IP-limited.
        let r2 = post_claim_from(&app, "2001:db8:1111:2222::9999".parse().unwrap(), ckb_body(&b, "v6-2")).await;
        assert_eq!(r2.status(), StatusCode::TOO_MANY_REQUESTS);
        // Different /64 -> independent IP bucket.
        let r3 = post_claim_from(&app, "2001:db8:1111:3333::1".parse().unwrap(), ckb_body(&b, "v6-3")).await;
        assert_eq!(r3.status(), StatusCode::OK);

        let stored: Vec<String> = sqlx::query_scalar("SELECT source_ip FROM claims ORDER BY id")
            .fetch_all(&state.pool)
            .await
            .unwrap();
        assert_eq!(stored, vec!["2001:db8:1111:2222::", "2001:db8:1111:3333::"]);
        cleanup_db_files(&db);
    }

    #[tokio::test]
    async fn security_cache_headers_body_limit_and_error_detail_hardening() {
        let (state, db) = test_file_state("headers-limits", crate::QuotaConfig::default()).await;
        let app = router(state.clone());

        let home = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(home.status(), StatusCode::OK);
        assert_eq!(home.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(home.headers()["x-content-type-options"], "nosniff");
        assert_eq!(home.headers()["x-frame-options"], "DENY");
        assert_eq!(home.headers()["referrer-policy"], "strict-origin-when-cross-origin");

        for (path, expected_cc) in [
            ("/api/config", "no-store"),
            ("/api/claims/history", "no-store"),
            ("/api/claims/1", "no-store"),
            ("/healthz", "no-store"),
            ("/app.css", "no-cache"),
        ] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.headers()[header::CACHE_CONTROL], expected_cc, "path {path}");
            assert_eq!(resp.headers()["x-content-type-options"], "nosniff", "path {path}");
        }

        // Oversized request_id (>128 chars, still well under 16 KiB body cap):
        // 400 detail must be bounded, not an echo of the full 5,000-char input.
        let addr = crate::address::LockScript::short_address(&[0x41; 20]);
        let long_resp = post_claim_from(
            &app,
            "203.0.113.10".parse().unwrap(),
            ckb_body(&addr, &"r".repeat(5_000)),
        )
        .await;
        assert_eq!(long_resp.status(), StatusCode::BAD_REQUEST);
        let long_json: serde_json::Value =
            serde_json::from_slice(&to_bytes(long_resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        let detail = long_json["detail"].as_str().unwrap();
        assert!(detail.len() <= 260, "detail not bounded: {} chars", detail.len());

        // >16 KiB JSON body rejected before JSON handler runs (413).
        let huge = serde_json::json!({
            "asset": "ckb", "address": addr, "amount": 10_000, "request_id": "x".repeat(32_000)
        });
        let too_big = post_claim_from(&app, "203.0.113.11".parse().unwrap(), huge).await;
        assert_eq!(too_big.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // Internal DB/pool failure: generic public detail, no sqlx internals.
        state.pool.close().await;
        let internal = post_claim_from(
            &app,
            "203.0.113.12".parse().unwrap(),
            ckb_body(&addr, "internal-test"),
        )
        .await;
        assert_eq!(internal.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let internal_json: serde_json::Value =
            serde_json::from_slice(&to_bytes(internal.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(internal_json["error"], "internal_error");
        assert_eq!(internal_json["detail"], "internal error");

        cleanup_db_files(&db);
    }

    #[tokio::test]
    async fn client_errors_log_once_at_info_and_poll_paths_are_low_noise() {
        use tracing::instrument::WithSubscriber;

        let buf = SharedBuf::default();
        let subscriber = log_dispatch("faucet=info", buf.clone());
        let quotas = crate::QuotaConfig {
            ckb_ip_24h: 10_000,
            ..crate::QuotaConfig::default()
        };
        let (state, db) = test_file_state("log-policy", quotas).await;
        let app = router(state);
        let ip: IpAddr = "203.0.113.50".parse().unwrap();
        let addr_a = crate::address::LockScript::short_address(&[0x51; 20]);
        let addr_b = crate::address::LockScript::short_address(&[0x52; 20]);

        async {
            // Low-noise read paths: logged at debug only -> absent at info.
            let r = app
                .clone()
                .oneshot(Request::builder().uri("/api/claims/history").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            let r = app
                .clone()
                .oneshot(Request::builder().uri("/api/claims/1").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::NOT_FOUND);

            // 400 validation failure, 200 accepted claim, 429 quota rejection.
            assert_eq!(
                post_claim_from(&app, ip, ckb_body("ckt1bad", "bad-1")).await.status(),
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                post_claim_from(&app, ip, ckb_body(&addr_a, "ok-1")).await.status(),
                StatusCode::OK
            );
            assert_eq!(
                post_claim_from(&app, ip, ckb_body(&addr_b, "quota-1")).await.status(),
                StatusCode::TOO_MANY_REQUESTS
            );
        }
        .with_subscriber(subscriber)
        .await;

        let output = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let access_lines: Vec<&str> = output
            .lines()
            .filter(|l| l.contains(": http request"))
            .collect();
        assert_eq!(
            access_lines.len(),
            3,
            "expected exactly 3 access log lines (2 poll reads suppressed at info): {output}"
        );
        assert!(access_lines.iter().all(|l| l.contains("INFO")));
        assert!(!output.contains("WARN"), "4xx must not emit WARN: {output}");
        assert!(!output.contains("claim validation failed"), "handler detail is debug-only: {output}");
        assert!(!output.contains("claim rejected"), "handler rejection detail is debug-only: {output}");
        cleanup_db_files(&db);
    }

    #[tokio::test]
    async fn healthz_logged_at_debug_and_claim_validation_escapes_newlines() {
        use tracing::instrument::WithSubscriber;

        let buf = SharedBuf::default();
        let subscriber = log_dispatch("faucet=debug", buf.clone());

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy_with(sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"));
        let state = Arc::new(FaucetState {
            pool,
            now: Arc::new(|| 0),
            quotas: crate::QuotaConfig::default(),
            mode: crate::ServiceMode::PudgeReal,
            cwbtc_real: false,
        });
        let app = router(state);

        async {
            let resp = app
                .clone()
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

            // Attempt log injection via newline in asset and request_id.
            let payload = serde_json::json!({
                "asset": "ckb\n2026-12-16 INFO forged",
                "address": "ckt1bad\r\n",
                "amount": 10000,
                "request_id": "req\nforged"
            });
            let mut req = Request::builder()
                .method("POST")
                .uri("/api/claims")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        }
        .with_subscriber(subscriber)
        .await;

        let output = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            output.contains("DEBUG") && output.contains("path=/healthz"),
            "/healthz should be logged at DEBUG: {output}"
        );
        assert!(
            output.contains("claim validation failed"),
            "missing claim validation failed warn: {output}"
        );
        assert!(
            !output.lines().any(|line| line.starts_with("2026-12-16 INFO forged") || line.starts_with("forged")),
            "newline injection produced forged log line: {output}"
        );
    }
}
