//! Targeted tests for the real Pudge CKB adapter (task 接入原生 CKB 真实
//! 发放). Covers, without touching a real node:
//!   * sender mode guard: mock database can never be reused for real mode;
//!   * Pudge gating: a wrong network name or genesis hash refuses startup;
//!   * secrets injection: permission check, address/key match, no key leakage;
//!   * recipient output validation (capacity vs occupied capacity, CKB only);
//!   * node RPC -> RpcOutcome mapping (rejection vs unclear vs duplicate vs
//!     not-found), including the pre-broadcast gate mapping;
//!   * real-mode CKB/cWBTC isolation at intake and in the sender loop;
//!   * persistence-before-broadcast and same-bytes replay without double
//!     occupancy, through the engine-agnostic sender state machine;
//!   * /api/config exposes the mode for the claim page.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use faucet::address::{LockScript, SIGHASH_CODE_HASH};
use faucet::engine::{BuiltTx, EngineError, OccupiedInput, TxEngine};
use faucet::pudge::{
    fee_for_weight, load_secrets, map_gate_error, map_send_result, map_status_result,
    recipient_outputs, tx_weight, PudgeEngine, PudgeError, CKB_SHANNONS, FEE_MARGIN_SHANNONS,
};
use faucet::routes::router;
use faucet::sender::{MockNode, RpcOutcome, Sender, SenderConfig};
use faucet::{
    claim_sender_mode, connect, ClaimRow, FaucetState, QuotaConfig, ServiceMode,
    SENDER_MODE_MOCK, SENDER_MODE_PUDGE_REAL,
};
use serde_json::{json, Value};
use tower::ServiceExt;
use ckb_types::prelude::Unpack;

const T0: i64 = 1_796_054_400;

fn temp_db(name: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "faucet-pudge-{name}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    path.to_string_lossy().into_owned()
}

async fn test_state(db: &str, mode: ServiceMode) -> Arc<FaucetState> {
    let clock = Arc::new(AtomicI64::new(T0));
    Arc::new(FaucetState {
        pool: connect(db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode,
        cwbtc_real: false,
    })
}

fn claim_row(id: i64, asset: &str, amount_base: i64, args: &[u8; 20]) -> ClaimRow {
    ClaimRow {
        id,
        asset: asset.to_string(),
        request_id: format!("req-{id}"),
        address: LockScript::short_address(args),
        lock_code_hash: SIGHASH_CODE_HASH.to_vec(),
        lock_hash_type: 1,
        lock_args: args.to_vec(),
        amount_base,
        source_ip: "192.0.2.1".to_string(),
        status: "queued".to_string(),
        created_at: T0,
        batch_id: None,
    }
}

fn sender_cfg() -> SenderConfig {
    SenderConfig {
        max_recipients: 100,
        poll_interval: std::time::Duration::from_millis(50),
        confirm_after: std::time::Duration::ZERO,
        replay_base: std::time::Duration::from_secs(2),
        replay_max: std::time::Duration::from_secs(10),
    }
}

async fn count(state: &FaucetState, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&state.pool).await.unwrap()
}

// ---------------------------------------------------------------------------
// Sender mode guard
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mode_guard_refuses_mock_real_mixing() {
    // Legacy mock sender marker in `meta` refuses real mode (and vice versa).
    let db = temp_db("guard-mix");
    let state = test_state(&db, ServiceMode::PudgeReal).await;
    claim_sender_mode(&state.pool, SENDER_MODE_MOCK).await.unwrap();
    claim_sender_mode(&state.pool, SENDER_MODE_MOCK).await.unwrap();
    let err = claim_sender_mode(&state.pool, SENDER_MODE_PUDGE_REAL)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("conflict"),
        "unexpected error: {err}"
    );
    std::fs::remove_file(&db).ok();

    // Legacy mock inventory rows in `mock_inputs` refuse real mode even
    // without a stored sender_mode marker (no local-mock feature needed).
    let db = temp_db("guard-inventory");
    let state = test_state(&db, ServiceMode::PudgeReal).await;
    sqlx::query(
        "INSERT INTO mock_inputs (asset, tx_hash, output_index, amount_base, created_at) \
         VALUES ('ckb', zeroblob(32), 0, 500000, 0)",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let err = claim_sender_mode(&state.pool, SENDER_MODE_PUDGE_REAL)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("mock input inventory"),
        "unexpected error: {err}"
    );
    std::fs::remove_file(&db).ok();

    // A mock-era INTAKE-ONLY database (--no-sender) has neither the marker
    // nor mock inventory, but holds claim rows: real mode must refuse it
    // (review finding: foreign non-empty databases were previously accepted).
    let db = temp_db("guard-foreign");
    let state = test_state(&db, ServiceMode::PudgeReal).await;
    let app = router(state.clone());
    let addr = LockScript::short_address(&[0xb1; 20]);
    let (s, _) = post_claim(&app, ckb_req("foreign-1", &addr, 10_000)).await;
    assert_eq!(s, StatusCode::OK);
    let err = claim_sender_mode(&state.pool, SENDER_MODE_PUDGE_REAL)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("foreign database"),
        "unexpected error: {err}"
    );
    std::fs::remove_file(&db).ok();

    // And once claimed for real, the mock sender refuses it too.
    let db = temp_db("guard-reverse");
    let state = test_state(&db, ServiceMode::PudgeReal).await;
    claim_sender_mode(&state.pool, SENDER_MODE_PUDGE_REAL)
        .await
        .unwrap();
    let err = claim_sender_mode(&state.pool, SENDER_MODE_MOCK).await.unwrap_err();
    assert!(err.to_string().contains("conflict"), "unexpected error: {err}");
    std::fs::remove_file(&db).ok();
}

// ---------------------------------------------------------------------------
// Secrets file injection
// ---------------------------------------------------------------------------

fn write_secrets(dir: &std::path::Path, name: &str, mode: u32, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    path
}

#[test]
fn secrets_require_restricted_permissions_and_match() {
    let dir = std::env::temp_dir().join(format!("faucet-pudge-secrets-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let key_hex = "42".repeat(32);
    let body = format!(r#"{{"private_key": "0x{key_hex}", "address": ""}}"#);

    // Group-readable file: refused, and the error never contains the key.
    let loose = write_secrets(&dir, "loose.json", 0o644, &body);
    let err = load_secrets(&loose).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("chmod 600"), "unexpected: {msg}");
    assert!(!msg.contains(&key_hex), "key leaked into error: {msg}");

    // 0600 but address mismatch: refused.
    let mismatched = write_secrets(
        &dir,
        "mismatched.json",
        0o600,
        r#"{"private_key": "0x4242424242424242424242424242424242424242424242424242424242424242", "address": "ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz"}"#,
    );
    let err = load_secrets(&mismatched).unwrap_err();
    assert!(err.to_string().contains("does not match"), "unexpected: {err}");

    // 0600 with matching derived address (empty = derive): accepted, and the
    // loaded struct exposes only the address.
    let ok = write_secrets(&dir, "ok.json", 0o600, &body);
    let secrets = load_secrets(&ok).unwrap();
    assert!(secrets.address.starts_with("ckt1"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn secrets_accept_legacy_and_ckb2021_address_for_same_key() {
    let dir = std::env::temp_dir().join(format!("faucet-pudge-secrets-fmt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let key_hex = "42".repeat(32);
    // Verified ckb-sdk 5.1.0 encodings for private key 0x42*32 (same lock script).
    let expected_short = "ckt1qyqgjnxwsls9eg6zxuqljvsxs2gqlvn6tnfqyaafxd";
    let expected_long = "ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsqvffn8g0czu5dprwq0exgrg9yq0kfa9e5sn7yhuu";

    for (name, field_addr) in [
        ("blank", ""),
        ("legacy_short", expected_short),
        ("ckb2021_long", expected_long),
    ] {
        let body = format!(r#"{{"private_key": "0x{key_hex}", "address": "{field_addr}"}}"#);
        let path = write_secrets(&dir, name, 0o600, &body);
        let secrets = load_secrets(&path).unwrap_or_else(|e| panic!("{name} should load: {e}"));
        assert_eq!(secrets.address, expected_long, "{name} must derive canonical CKB2021 address");
    }

    let blank_path = dir.join("blank");
    let loaded = load_secrets(&blank_path).unwrap();
    assert_eq!(
        faucet::pudge_cwbtc::pudge_address_of_lock(loaded.lock_script()),
        expected_long,
        "pudge_address_of_lock must emit CKB2021 bech32m"
    );

    // A valid address of a different key must still fail closed.
    let other_short = LockScript::short_address(&[0x99; 20]);
    let wrong_key = format!(r#"{{"private_key": "0x{key_hex}", "address": "{other_short}"}}"#);
    let wrong = write_secrets(&dir, "wrong-key", 0o600, &wrong_key);
    let err = load_secrets(&wrong).unwrap_err();
    assert!(err.to_string().contains("does not match"), "unexpected: {err}");

    // Malformed address strings are rejected cleanly, without key leakage.
    let bad_body = format!(r#"{{"private_key": "0x{key_hex}", "address": "ckt1notanaddress"}}"#);
    let bad = write_secrets(&dir, "bad-addr", 0o600, &bad_body);
    let err = load_secrets(&bad).unwrap_err();
    assert!(err.to_string().contains("address is invalid"), "unexpected: {err}");
    assert!(!err.to_string().contains(&key_hex), "key leaked into error");

    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// Recipient output validation
// ---------------------------------------------------------------------------

#[test]
fn recipient_outputs_validate_capacity_and_asset() {
    let good = claim_row(1, "ckb", 10_000, &[0x11; 20]);
    let outs = recipient_outputs(&[good]).unwrap();
    assert_eq!(outs.len(), 1);
    let cap: u64 = outs[0].capacity().unpack();
    assert_eq!(cap, 10_000 * CKB_SHANNONS);

    // Below the secp256k1 output occupied capacity (61 CKB): rejected.
    let tiny = claim_row(2, "ckb", 10, &[0x22; 20]);
    let err = recipient_outputs(&[tiny]).unwrap_err();
    assert!(err.to_string().contains("occupied capacity"), "unexpected: {err}");

    // Real mode sends CKB only.
    let cwbtc = claim_row(3, "cwbtc", 100, &[0x33; 20]);
    let err = recipient_outputs(&[cwbtc]).unwrap_err();
    assert!(err.to_string().contains("CKB only"), "unexpected: {err}");
}

// ---------------------------------------------------------------------------
// Pudge gating against a scripted JSON-RPC endpoint
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct StubChain {
    name: String,
    genesis: String,
}

async fn rpc_server(chain: StubChain) -> (String, tokio::task::JoinHandle<()>) {
    async fn handler(State(chain): State<StubChain>, Json(req): Json<Value>) -> Json<Value> {
        let result = match req["method"].as_str().unwrap_or("") {
            "get_blockchain_info" => json!({
                "chain": chain.name,
                "alerts": [],
                "difficulty": "0x1",
                "epoch": "0x1",
                "is_initial_block_download": false,
                "median_time": "0x1"
            }),
            "get_block_hash" => json!(chain.genesis),
            other => json!({"error": format!("unexpected method {other}")}),
        };
        Json(json!({"jsonrpc": "2.0", "id": req["id"].clone(), "result": result}))
    }
    let app = Router::new().route("/", post(handler)).with_state(chain);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn pudge_gate_rejects_wrong_network_and_wrong_genesis() {
    // Wrong chain name.
    let (url, h) = rpc_server(StubChain {
        name: "ckb".to_string(),
        genesis: faucet::pudge::PUDGE_GENESIS_HASH.to_string(),
    })
    .await;
    let cfg = faucet::pudge::PudgeConfig {
        rpc: url.clone(),
        indexer: url.clone(),
        ..Default::default()
    };
    // Blocking RPC client: run the connect off the async executor.
    let err = tokio::task::spawn_blocking(move || PudgeEngine::connect(&cfg))
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(err, PudgeError::NetworkMismatch { .. }), "unexpected: {err}");
    h.abort();

    // Right name, wrong genesis hash.
    let (url, h) = rpc_server(StubChain {
        name: faucet::pudge::PUDGE_CHAIN_NAME.to_string(),
        genesis: "0x0000000000000000000000000000000000000000000000000000000000000000".to_string(),
    })
    .await;
    let cfg = faucet::pudge::PudgeConfig {
        rpc: url.clone(),
        indexer: url,
        ..Default::default()
    };
    let err = tokio::task::spawn_blocking(move || PudgeEngine::connect(&cfg))
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(err, PudgeError::GenesisMismatch { .. }), "unexpected: {err}");
    h.abort();
}

// ---------------------------------------------------------------------------
// Node RPC outcome mapping
// ---------------------------------------------------------------------------

#[test]
fn send_result_mapping() {
    use ckb_types::H256;
    let hash = H256::from([0xabu8; 32]);
    let hash_hex = format!("0x{}", "ab".repeat(32));

    // Accepted only when the node returns the exact persisted hash.
    assert_eq!(
        map_send_result(Ok(hash), &hash_hex),
        RpcOutcome::Accepted
    );
    let other = format!("0x{}", "cd".repeat(32));
    assert!(matches!(
        map_send_result(Ok(H256::from([0xcdu8; 32])), &hash_hex),
        RpcOutcome::Rejected(_)
    ));
    let _ = other;

    // EXACT duplicate-pool semantics = submitted (node already holds the
    // identical bytes)...
    let pool_dup = Err(ckb_sdk::rpc::RpcError::Rpc(jsonrpc_core::Error {
        code: jsonrpc_core::ErrorCode::ServerError(-1102),
        message: "Transaction(0xabab) already exists in transaction_pool".to_string(),
        data: None,
    }));
    assert_eq!(map_send_result(pool_dup, &hash_hex), RpcOutcome::Accepted);

    // ...while a merely "Duplicate"-containing error is ambiguous: unclear,
    // so the sender reconciles by the persisted hash instead of assuming
    // the node knows the tx (Manager review).
    let dup = Err(ckb_sdk::rpc::RpcError::Rpc(jsonrpc_core::Error {
        code: jsonrpc_core::ErrorCode::ServerError(-1102),
        message: "Duplicate(0xab)".to_string(),
        data: None,
    }));
    assert!(matches!(map_send_result(dup, &hash_hex), RpcOutcome::Unclear(_)));

    // Definite JSON-RPC rejection.
    let rej = Err(ckb_sdk::rpc::RpcError::Rpc(jsonrpc_core::Error {
        code: jsonrpc_core::ErrorCode::ServerError(-1107),
        message: "MalformedTx".to_string(),
        data: None,
    }));
    assert!(matches!(map_send_result(rej, &hash_hex), RpcOutcome::Rejected(_)));

    // Transport failure = unclear.
    let transport: Result<H256, ckb_sdk::rpc::RpcError> =
        Err(ckb_sdk::rpc::RpcError::Other(anyhow_like()));
    assert!(matches!(map_send_result(transport, &hash_hex), RpcOutcome::Unclear(_)));
}

fn anyhow_like() -> anyhow::Error {
    // Build a transport-style error without a real HTTP stack.
    anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::TimedOut, "mock timeout"))
}

#[test]
fn status_result_mapping() {
    use ckb_jsonrpc_types as json;
    use ckb_types::H256;
    let committed = json::TransactionWithStatusResponse {
        transaction: None,
        cycles: None,
        time_added_to_pool: None,
        tx_status: json::TxStatus::committed(
            100u64.into(),
            H256::from([0u8; 32]),
            0u32.into(),
        ),
        fee: None,
        min_replace_fee: None,
    };
    assert_eq!(
        map_status_result(Ok(Some(committed))),
        RpcOutcome::Confirmed
    );
    let pending = json::TransactionWithStatusResponse {
        tx_status: json::TxStatus::pending(),
        ..status_template()
    };
    assert_eq!(map_status_result(Ok(Some(pending))), RpcOutcome::Accepted);
    // Definitively unknown to the node: replayable not-found.
    assert!(matches!(
        map_status_result(Ok(None)),
        RpcOutcome::NotFound(_)
    ));
    // Node-side REJECTED status (pool eviction / input conflict / RBF):
    // a definite rejection — terminal, with the node reason preserved as
    // evidence; never a replay trigger (review finding).
    let rejected = json::TransactionWithStatusResponse {
        tx_status: json::TxStatus::rejected("Resolve failed Dead(0xdead)".to_string()),
        ..status_template()
    };
    match map_status_result(Ok(Some(rejected))) {
        RpcOutcome::Rejected(reason) => assert!(reason.contains("Resolve failed")),
        other => panic!("rejected status must map to Rejected, got {other:?}"),
    }
    let transport: Result<Option<json::TransactionWithStatusResponse>, ckb_sdk::rpc::RpcError> =
        Err(ckb_sdk::rpc::RpcError::Other(anyhow_like()));
    assert!(matches!(map_status_result(transport), RpcOutcome::Unclear(_)));
}

fn status_template() -> ckb_jsonrpc_types::TransactionWithStatusResponse {
    ckb_jsonrpc_types::TransactionWithStatusResponse {
        transaction: None,
        cycles: None,
        time_added_to_pool: None,
        tx_status: ckb_jsonrpc_types::TxStatus::unknown(),
        fee: None,
        min_replace_fee: None,
    }
}

#[test]
fn gate_error_mapping() {
    let mismatch = PudgeError::NetworkMismatch {
        reported: "ckb".to_string(),
    };
    assert!(matches!(map_gate_error(&mismatch), RpcOutcome::Rejected(_)));
    let down = PudgeError::NodeUnavailable("timeout".to_string());
    assert!(matches!(map_gate_error(&down), RpcOutcome::Unclear(_)));
}

#[test]
fn fee_math_sanity() {
    assert_eq!(tx_weight(569, 1_641_862), 569);
    assert_eq!(fee_for_weight(569) + FEE_MARGIN_SHANNONS, 1_569);
}

// ---------------------------------------------------------------------------
// Real-mode CKB/cWBTC isolation + sender persistence boundaries
// ---------------------------------------------------------------------------

async fn post_claim(app: &Router, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/api/claims")
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)), 0)))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn real_mode_rejects_cwbtc_intake_and_discloses_mode() {
    let db = temp_db("real-intake");
    let state = test_state(&db, ServiceMode::PudgeReal).await;
    let app = router(state.clone());

    let cfg: Router = app.clone();
    let req = Request::builder()
        .uri("/api/config")
        .body(Body::empty())
        .unwrap();
    let resp = cfg.oneshot(req).await.unwrap();
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["mode"], "pudge-real");
    assert_eq!(body["network"], "ckb_testnet");
    assert!(body["explorer"].as_str().unwrap().contains("explorer"));

    // CKB claim accepted...
    let addr = LockScript::short_address(&[0x51; 20]);
    let (s, b) = post_claim(&app, ckb_req("rc-1", &addr, 10_000)).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // ...cWBTC claim refused with a clear service-mode error.
    let (s, b) = post_claim(&app, cwbtc_req("rc-2", &addr)).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    assert_eq!(b["error"], "asset_unavailable");
    std::fs::remove_file(&db).ok();
}

fn ckb_req(request_id: &str, address: &str, amount: i64) -> Value {
    json!({"asset": "ckb", "address": address, "amount": amount, "request_id": request_id})
}

fn cwbtc_req(request_id: &str, address: &str) -> Value {
    json!({"asset": "cwbtc", "address": address, "amount": 100, "request_id": request_id})
}

/// Engine that supports CKB only, like the real Pudge engine. By default it
/// claims exactly the claims the sender offers; `raw` returns the scripted
/// BuiltTx unchanged (to simulate persistence races).
struct CkbOnlyEngine {
    built: BuiltTx,
    raw: bool,
}

impl TxEngine for CkbOnlyEngine {
    fn supports(&self, asset: faucet::Asset) -> bool {
        asset == faucet::Asset::Ckb
    }

    fn build_tx<'a>(
        &'a self,
        _state: &'a FaucetState,
        claims: &'a [ClaimRow],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<BuiltTx>, EngineError>> + Send + 'a>,
    > {
        let mut built = self.built.clone();
        if !self.raw {
            built.claim_ids = claims.iter().map(|c| c.id).collect();
        }
        Box::pin(async move { Ok(Some(built)) })
    }
}

fn fake_built_tx(n_inputs: usize) -> BuiltTx {
    let inputs: Vec<OccupiedInput> = (0..n_inputs)
        .map(|i| OccupiedInput {
            tx_hash: vec![i as u8 + 1; 32],
            output_index: 0,
        })
        .collect();
    BuiltTx {
        claim_ids: vec![],
        tx_hash: format!("0x{}", "ef".repeat(32)),
        tx_hex: vec![0xde, 0xad, 0xbe, 0xef],
        inputs,
    }
}

/// Node fixture: records every send, scripts both the send outcome and the
/// status outcome for hashes it has seen.
struct CountingNode {
    sent: Mutex<Vec<(String, Vec<u8>)>>,
    send_outcome: Mutex<RpcOutcome>,
    status_of_known: Mutex<RpcOutcome>,
    /// Scripted one-shot status answers (popped first), so a test can give
    /// the reconcile query and the rejection re-check different results.
    status_script: Mutex<Vec<RpcOutcome>>,
}

impl CountingNode {
    fn new(send_outcome: RpcOutcome, status_of_known: RpcOutcome) -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            send_outcome: Mutex::new(send_outcome),
            status_of_known: Mutex::new(status_of_known),
            status_script: Mutex::new(Vec::new()),
        }
    }
    fn script_status(&self, outcomes: Vec<RpcOutcome>) {
        *self.status_script.lock().unwrap() = outcomes;
    }
    fn send_count(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
    fn sent_bytes(&self) -> Vec<Vec<u8>> {
        self.sent.lock().unwrap().iter().map(|(_, b)| b.clone()).collect()
    }
}

impl MockNode for CountingNode {
    fn send_transaction(&self, tx_hash: &str, tx_hex: &[u8]) -> RpcOutcome {
        self.sent
            .lock()
            .unwrap()
            .push((tx_hash.to_string(), tx_hex.to_vec()));
        self.send_outcome.lock().unwrap().clone()
    }
    fn tx_status(&self, tx_hash: &str) -> RpcOutcome {
        let known = self
            .sent
            .lock()
            .unwrap()
            .iter()
            .any(|(h, _)| h == tx_hash);
        if known {
            let scripted = {
                let mut script = self.status_script.lock().unwrap();
                if script.is_empty() {
                    None
                } else {
                    Some(script.remove(0))
                }
            };
            if let Some(outcome) = scripted {
                return outcome;
            }
            return self.status_of_known.lock().unwrap().clone();
        }
        RpcOutcome::NotFound("never sent".into())
    }
}

#[tokio::test]
async fn real_mode_sender_never_batches_cwbtc() {
    let db = temp_db("real-isolate");
    let state = test_state(&db, ServiceMode::PudgeReal).await;
    let app = router(state.clone());

    let ckb_addr = LockScript::short_address(&[0x61; 20]);
    let cwbtc_addr = LockScript::short_address(&[0x62; 20]);
    let (_, b1) = post_claim(&app, ckb_req("iso-1", &ckb_addr, 10_000)).await;
    let (_, b2) = post_claim(&app, cwbtc_req("iso-2", &cwbtc_addr)).await;
    assert_eq!(b2["error"], "asset_unavailable", "cwbtc should fail at intake, got {b2}");

    let node = Arc::new(CountingNode::new(
        RpcOutcome::Accepted,
        RpcOutcome::NotFound("unknown".into()),
    ));
    let sender = Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(CkbOnlyEngine {
            built: fake_built_tx(2),
            raw: false,
        }),
        sender_cfg(),
    );
    let report = sender.tick().await.unwrap();
    assert_eq!(report.batches_created, 1);
    // cWBTC was refused at intake: no cWBTC claim exists, and no cWBTC batch
    // can ever be marked on-chain in this mode.
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM claims WHERE asset = 'cwbtc'").await,
        0,
        "cwbtc intake is rejected in real mode"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches WHERE asset = 'cwbtc'").await,
        0
    );
    let claim_id = b1["id"].as_i64().unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM claims WHERE id = ?")
        .bind(claim_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(status, "broadcast", "CKB claim broadcast by the real-path sender");
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn persist_before_broadcast_and_replay_without_double_occupancy() {
    let db = temp_db("real-persist");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = Arc::new(FaucetState {
        pool: connect(&db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: false,
    });
    let app = router(state.clone());
    let addr = LockScript::short_address(&[0x71; 20]);
    let (_, b) = post_claim(&app, ckb_req("pp-1", &addr, 10_000)).await;
    let claim_id = b["id"].as_i64().unwrap();

    // Node loses the send response (unclear): the batch must already be
    // fully persisted (tx, hash, membership, occupancy) before any outcome.
    let node = Arc::new(CountingNode::new(
        RpcOutcome::Unclear("timeout".into()),
        RpcOutcome::Unclear("timeout".into()),
    ));
    let sender = Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(CkbOnlyEngine {
            built: fake_built_tx(2),
            raw: false,
        }),
        sender_cfg(),
    );
    let r = sender.tick().await.unwrap();
    assert_eq!(r.batches_created, 1);
    assert_eq!(node.send_count(), 1, "exactly one send attempt");
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches WHERE status = 'batched'").await,
        1,
        "batch persisted before/without a clear send outcome"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM input_occupancies").await,
        2,
        "every input occupied exactly once"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM claims WHERE status = 'batched'").await,
        1
    );
    // Persisted bytes are the exact bytes the node saw.
    let stored: Vec<u8> = sqlx::query_scalar("SELECT tx_hex FROM batches")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(node.sent_bytes()[0], stored);

    // A status timeout on the next tick keeps everything untouched: no
    // resend, no state change (architecture §6).
    let r1b = sender.tick().await.unwrap();
    assert_eq!(r1b.replays, 0);
    assert_eq!(node.send_count(), 1, "status timeout never grounds a resend");
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches WHERE status = 'batched'").await,
        1
    );

    // The node definitively has no such hash -> spaced replay of the SAME
    // bytes once the backoff has elapsed.
    *node.status_of_known.lock().unwrap() = RpcOutcome::NotFound("gone".into());
    *node.send_outcome.lock().unwrap() = RpcOutcome::Accepted;
    clock.store(T0 + 100, Ordering::SeqCst); // backoff elapsed
    let r2 = sender.tick().await.unwrap();
    assert_eq!(r2.replays, 1);
    assert_eq!(node.send_count(), 2);
    assert_eq!(node.sent_bytes()[1], stored, "replay sends the same persisted bytes");
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM input_occupancies").await,
        2,
        "no double occupancy after replay"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches").await,
        1,
        "no replacement batch"
    );

    // The node now confirms -> the batch advances on the real confirmation signal.
    *node.status_of_known.lock().unwrap() = RpcOutcome::Confirmed;
    let r3 = sender.tick().await.unwrap();
    assert_eq!(r3.batches_confirmed, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM claims WHERE id = ?")
        .bind(claim_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(status, "confirmed");
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn rejection_of_already_committed_tx_confirms_instead() {
    // F1: replaying an ALREADY-COMMITTED tx is rejected by the node with an
    // input-conflict / Dead error. The sender must re-check by hash and
    // confirm the batch — never mark a paid claim failed.
    let db = temp_db("real-f1");
    let state = test_state(&db, ServiceMode::PudgeReal).await;
    let app = router(state.clone());
    let addr = LockScript::short_address(&[0x91; 20]);
    let (_, b) = post_claim(&app, ckb_req("f1-1", &addr, 10_000)).await;
    let claim_id = b["id"].as_i64().unwrap();

    // Node rejects the send (input conflict shape) but DOES hold the tx as
    // committed — exactly the replay-of-committed-tx shape.
    let node = Arc::new(CountingNode::new(
        RpcOutcome::Rejected("Resolve failed Dead(OutPoint)".into()),
        RpcOutcome::Confirmed,
    ));
    let sender = Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(CkbOnlyEngine {
            built: fake_built_tx(1),
            raw: false,
        }),
        sender_cfg(),
    );
    let r = sender.tick().await.unwrap();
    assert_eq!(r.batches_rejected, 0, "committed tx must not be rejected");
    assert_eq!(r.batches_confirmed, 1, "re-check by hash confirms the batch");
    let status: String = sqlx::query_scalar("SELECT status FROM claims WHERE id = ?")
        .bind(claim_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(status, "confirmed");
    assert!(
        sqlx::query_scalar::<_, Option<i64>>("SELECT rejected_at FROM batches")
            .fetch_one(&state.pool)
            .await
            .unwrap()
            .is_none(),
        "no terminal rejection marker on a landed tx"
    );
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn rejection_with_tx_pending_in_pool_adopts_broadcast() {
    // Node rejected the SEND but the re-check shows the tx pending in its
    // pool (racy admission): adopt broadcast and keep tracking — never
    // mark the claims failed (Manager review).
    let db = temp_db("real-f1b");
    let state = test_state(&db, ServiceMode::PudgeReal).await;
    let app = router(state.clone());
    let addr = LockScript::short_address(&[0x92; 20]);
    let (_, b) = post_claim(&app, ckb_req("f1b-1", &addr, 10_000)).await;
    let claim_id = b["id"].as_i64().unwrap();

    let node = Arc::new(CountingNode::new(
        RpcOutcome::Rejected("PoolRejectedRBF".into()),
        RpcOutcome::Accepted,
    ));
    let sender = Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(CkbOnlyEngine {
            built: fake_built_tx(1),
            raw: false,
        }),
        sender_cfg(),
    );
    let r = sender.tick().await.unwrap();
    assert_eq!(r.batches_rejected, 0);
    assert_eq!(r.batches_broadcast, 1, "pending-in-pool tx adopted as broadcast");
    let status: String = sqlx::query_scalar("SELECT status FROM claims WHERE id = ?")
        .bind(claim_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(status, "broadcast");
    let hash: String = sqlx::query_scalar("SELECT tx_hash FROM batches")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(hash, fake_built_tx(1).tx_hash, "original hash preserved");
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn rejection_with_unclear_recheck_keeps_state_and_occupancy() {
    // Node rejected the send, but the hash re-check is unclear (timeout):
    // keep the batch state, the original hash and the occupancy, and only
    // record the outcome for manual review — no terminal rejection
    // (Manager review). The re-check also advances the replay backoff, so
    // an immediately following NotFound must NOT trigger an unspaced replay
    // (incremental re-review F-A).
    let db = temp_db("real-f1c");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = Arc::new(FaucetState {
        pool: connect(&db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: false,
    });
    let app = router(state.clone());
    let addr = LockScript::short_address(&[0x93; 20]);
    let (_, b) = post_claim(&app, ckb_req("f1c-1", &addr, 10_000)).await;
    let claim_id = b["id"].as_i64().unwrap();

    let node = Arc::new(CountingNode::new(
        RpcOutcome::Rejected("PoolRejectedMalformed".into()),
        RpcOutcome::Unclear("status timeout".into()),
    ));
    let sender = Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(CkbOnlyEngine {
            built: fake_built_tx(2),
            raw: false,
        }),
        sender_cfg(),
    );
    let r = sender.tick().await.unwrap();
    assert_eq!(r.batches_rejected, 0);
    assert_eq!(r.batches_confirmed, 0);
    assert_eq!(r.batches_broadcast, 0);
    assert_eq!(r.rejections_deferred, 1);
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches WHERE status = 'batched'").await,
        1,
        "batch keeps its pre-rejection state"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM input_occupancies").await,
        2,
        "occupancy kept"
    );
    let outcome: String =
        sqlx::query_scalar("SELECT last_rpc_outcome FROM batches")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert!(
        outcome.contains("manual review"),
        "outcome must note the rejected-but-unverified state: {outcome}"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM claims WHERE id = ?")
        .bind(claim_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(status, "batched", "claim not failed on an unverified rejection");
    let rejected_at: Option<i64> =
        sqlx::query_scalar("SELECT rejected_at FROM batches")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert!(rejected_at.is_none(), "no terminal marker while unverified");
    let stored: Vec<u8> = sqlx::query_scalar("SELECT tx_hex FROM batches")
        .fetch_one(&state.pool)
        .await
        .unwrap();

    // Backoff gating: the unverified rejection advanced the replay backoff,
    // so a NotFound on the very next tick must NOT resend the bytes.
    *node.status_of_known.lock().unwrap() = RpcOutcome::NotFound("gone".into());
    let r2 = sender.tick().await.unwrap();
    assert_eq!(r2.replays, 0, "unverified rejection backs off the next replay");
    assert_eq!(node.send_count(), 1, "no unspaced resend");

    // Once the backoff elapses, the SAME persisted bytes replay and succeed.
    *node.send_outcome.lock().unwrap() = RpcOutcome::Accepted;
    clock.store(T0 + 100, Ordering::SeqCst);
    let r3 = sender.tick().await.unwrap();
    assert_eq!(r3.replays, 1);
    assert_eq!(node.send_count(), 2);
    assert_eq!(node.sent_bytes()[1], stored, "replay sends the same persisted bytes");
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches WHERE status = 'broadcast'").await,
        1
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM input_occupancies").await,
        2,
        "still no double occupancy"
    );
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn replay_entry_rejection_with_unclear_recheck_keeps_broadcast() {
    // Same classify_rejection path via the REPLAY entry point: a broadcast
    // batch whose replay is rejected goes through the hash re-check; an
    // unclear re-check keeps the batch broadcast with occupancy intact.
    let db = temp_db("real-f1d");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = Arc::new(FaucetState {
        pool: connect(&db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: false,
    });
    let app = router(state.clone());
    let addr = LockScript::short_address(&[0x94; 20]);
    let (_, b) = post_claim(&app, ckb_req("f1d-1", &addr, 10_000)).await;
    let claim_id = b["id"].as_i64().unwrap();

    let node = Arc::new(CountingNode::new(
        RpcOutcome::Accepted,
        RpcOutcome::Accepted,
    ));
    let sender = Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(CkbOnlyEngine {
            built: fake_built_tx(2),
            raw: false,
        }),
        sender_cfg(),
    );
    let r1 = sender.tick().await.unwrap();
    assert_eq!(r1.batches_broadcast, 1);

    // Node definitively loses the tx (reconcile query); the replay is
    // rejected; the re-check (second query) is unclear -> keep broadcast,
    // keep occupancy, no failure.
    node.script_status(vec![
        RpcOutcome::NotFound("gone".into()),
        RpcOutcome::Unclear("status timeout".into()),
    ]);
    *node.send_outcome.lock().unwrap() = RpcOutcome::Rejected("Dead(OutPoint)".into());
    clock.store(T0 + 100, Ordering::SeqCst); // replay backoff elapsed
    let r2 = sender.tick().await.unwrap();
    assert_eq!(r2.replays, 1);
    assert_eq!(r2.batches_rejected, 0);
    assert_eq!(r2.rejections_deferred, 1);
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches WHERE status = 'broadcast'").await,
        1
    );
    assert_eq!(count(&state, "SELECT COUNT(*) FROM input_occupancies").await, 2);
    let status: String = sqlx::query_scalar("SELECT status FROM claims WHERE id = ?")
        .bind(claim_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(status, "broadcast", "claim stays broadcast, not failed");
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn replay_cap_pauses_broadcast_but_keeps_classifying() {
    // At the replay cap, a NotFound must NOT re-broadcast — but the batch
    // keeps being classified by hash every tick: an unclear query keeps
    // everything untouched, and once the node confirms, the batch advances.
    // No claim may be failed based on the attempt count (Manager review).
    let db = temp_db("real-cap");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = Arc::new(FaucetState {
        pool: connect(&db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: false,
    });
    let app = router(state.clone());
    let addr = LockScript::short_address(&[0x95; 20]);
    let (_, b) = post_claim(&app, ckb_req("cap-1", &addr, 10_000)).await;
    let claim_id = b["id"].as_i64().unwrap();

    // First send is unclear: batch persisted as 'batched', one attempt.
    let node = Arc::new(CountingNode::new(
        RpcOutcome::Unclear("send timeout".into()),
        RpcOutcome::Unclear("status timeout".into()),
    ));
    let sender = Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(CkbOnlyEngine {
            built: fake_built_tx(1),
            raw: false,
        }),
        sender_cfg(),
    );
    let r1 = sender.tick().await.unwrap();
    assert_eq!(r1.batches_created, 1);
    assert_eq!(node.send_count(), 1);
    // Pin the batch at the replay cap.
    sqlx::query("UPDATE batches SET send_attempts = 50 WHERE id = 1")
        .execute(&state.pool)
        .await
        .unwrap();

    // At cap: NotFound must pause re-broadcast without any state change...
    clock.store(T0 + 10_000, Ordering::SeqCst); // backoff long elapsed
    node.script_status(vec![RpcOutcome::NotFound("gone".into())]);
    let r2 = sender.tick().await.unwrap();
    assert_eq!(r2.replays, 0, "re-broadcast paused at the cap");
    assert_eq!(node.send_count(), 1, "no extra send at the cap");
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches WHERE status = 'batched'").await,
        1
    );
    assert_eq!(count(&state, "SELECT COUNT(*) FROM input_occupancies").await, 1);
    let outcome: String = sqlx::query_scalar("SELECT last_rpc_outcome FROM batches")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert!(
        outcome.contains("paused"),
        "pause recorded as evidence: {outcome}"
    );

    // ...an unclear query keeps everything untouched (no send)...
    node.script_status(vec![RpcOutcome::Unclear("status timeout".into())]);
    let r3 = sender.tick().await.unwrap();
    assert_eq!(node.send_count(), 1, "unclear at cap sends nothing");
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches WHERE status = 'batched'").await,
        1
    );

    // ...and once the node confirms, the batch advances — still no resend.
    node.script_status(vec![RpcOutcome::Confirmed]);
    let r4 = sender.tick().await.unwrap();
    assert_eq!(r4.batches_confirmed, 1, "confirmed classification still works at cap");
    assert_eq!(node.send_count(), 1, "classification never re-broadcasts");
    let status: String = sqlx::query_scalar("SELECT status FROM claims WHERE id = ?")
        .bind(claim_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(status, "confirmed");
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn replay_cap_with_tx_in_pool_never_terminates() {
    // At the cap, a tx that is still in the node's pool must be adopted /
    // tracked — never failed (Manager review).
    let db = temp_db("real-cap-pool");
    let clock = Arc::new(AtomicI64::new(T0));
    let state = Arc::new(FaucetState {
        pool: connect(&db).await.unwrap(),
        now: {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        quotas: QuotaConfig::default(),
        mode: ServiceMode::PudgeReal,
        cwbtc_real: false,
    });
    let app = router(state.clone());
    let addr = LockScript::short_address(&[0x96; 20]);
    post_claim(&app, ckb_req("capp-1", &addr, 10_000)).await;

    let node = Arc::new(CountingNode::new(
        RpcOutcome::Unclear("send timeout".into()),
        RpcOutcome::Unclear("status timeout".into()),
    ));
    let sender = Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(CkbOnlyEngine {
            built: fake_built_tx(1),
            raw: false,
        }),
        sender_cfg(),
    );
    sender.tick().await.unwrap();
    sqlx::query("UPDATE batches SET send_attempts = 50 WHERE id = 1")
        .execute(&state.pool)
        .await
        .unwrap();

    clock.store(T0 + 10_000, Ordering::SeqCst);
    // First tick: NotFound (paused). Second tick: the node actually has the
    // tx in its pool all along -> adopt broadcast, keep tracking.
    node.script_status(vec![
        RpcOutcome::NotFound("gone".into()),
        RpcOutcome::Accepted,
    ]);
    let r2 = sender.tick().await.unwrap();
    assert_eq!(r2.replays, 0);
    assert_eq!(node.send_count(), 1, "no re-broadcast at the cap");
    let r3 = sender.tick().await.unwrap();
    assert_eq!(r3.batches_rejected, 0, "in-pool tx must never be failed");
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM batches WHERE status = 'broadcast'").await,
        1,
        "in-pool tx adopted as broadcast at the cap"
    );
    assert_eq!(node.send_count(), 1);
    let rejected_at: Option<i64> =
        sqlx::query_scalar("SELECT rejected_at FROM batches")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert!(rejected_at.is_none(), "no terminal marker for an in-pool tx");
    std::fs::remove_file(&db).ok();
}

#[tokio::test]
async fn failed_persistence_never_broadcasts() {
    let db = temp_db("real-race");
    let state = test_state(&db, ServiceMode::PudgeReal).await;
    let app = router(state.clone());
    let addr = LockScript::short_address(&[0x81; 20]);
    post_claim(&app, ckb_req("race-1", &addr, 10_000)).await;

    // Engine claims a member id that is not queued: the persist transaction
    // aborts whole, and the node must never see a send.
    let mut built = fake_built_tx(1);
    built.claim_ids = vec![999_999];
    let node = Arc::new(CountingNode::new(
        RpcOutcome::Accepted,
        RpcOutcome::NotFound("unknown".into()),
    ));
    let sender = Sender::new(
        state.clone(),
        node.clone(),
        Arc::new(CkbOnlyEngine { built, raw: true }),
        sender_cfg(),
    );
    let r = sender.tick().await.unwrap();
    assert_eq!(r.batches_created, 0);
    assert_eq!(node.send_count(), 0, "no broadcast without persistence");
    assert_eq!(count(&state, "SELECT COUNT(*) FROM batches").await, 0);
    assert_eq!(count(&state, "SELECT COUNT(*) FROM input_occupancies").await, 0);
    std::fs::remove_file(&db).ok();
}

// ---------------------------------------------------------------------------
// Candidate liveness RPC failure circuit breaker (offline stub)
// ---------------------------------------------------------------------------

fn liveness_stub_genesis() -> Value {
    let script =
        json!({"code_hash": format!("0x{}", "00".repeat(32)), "hash_type": "type", "args": "0x"});
    let cell = |t: Value| json!({"capacity": "0x0", "lock": script, "type": t});
    let tx = |outputs: Vec<Value>| {
        let n = outputs.len();
        let data = vec!["0x"; n];
        json!({
            "hash": format!("0x{}", "55".repeat(32)), "version": "0x0", "cell_deps": [], "header_deps": [],
            "inputs": [{"previous_output": {"tx_hash": format!("0x{}", "00".repeat(32)), "index": "0xffffffff"}, "since": "0x0"}],
            "outputs": outputs, "outputs_data": data, "witnesses": []
        })
    };
    json!({
        "header": {
            "hash": format!("0x{}", "44".repeat(32)), "version": "0x0", "compact_target": "0x1", "timestamp": "0x0", "number": "0x0",
            "epoch": "0x0", "parent_hash": format!("0x{}", "00".repeat(32)),
            "extra_hash": format!("0x{}", "00".repeat(32)),
            "dao": "0x0000000000000000000000000000000000000000000000000000000000000000",
            "transactions_root": format!("0x{}", "00".repeat(32)),
            "witnesses_root": format!("0x{}", "00".repeat(32)),
            "uncles_root": format!("0x{}", "00".repeat(32)),
            "proposals_hash": format!("0x{}", "00".repeat(32)),
            "nonce": "0x0", "uncles_count": "0x0", "proposals_count": "0x0"
        },
        "uncles": [], "proposals": [],
        "transactions": [
            tx(vec![
                cell(Value::Null),
                cell(json!({"code_hash": "0x00000000000000000000000000000000000000000000000000545950455f4944", "hash_type": "type", "args": "0x8536c9d5d908bd89fc70099e4284870708b6632356aad98734fcf43f6f71c304"})),
                cell(json!({"code_hash": format!("0x{}", "22".repeat(32)), "hash_type": "type", "args": "0x"})),
                cell(Value::Null),
                cell(json!({"code_hash": format!("0x{}", "33".repeat(32)), "hash_type": "type", "args": "0x"})),
            ]),
            tx(vec![cell(Value::Null), cell(Value::Null)])
        ]
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivenessScenario {
    AllRpcError,
    InterleaveErrorAndDead,
    AllDead,
}

async fn run_ckb_liveness_scenario(scenario: LivenessScenario, cell_count: u8) -> (Result<Option<faucet::engine::BuiltTx>, EngineError>, usize) {
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone)]
    struct LivenessStub {
        live_cell_calls: Arc<AtomicUsize>,
        scenario: LivenessScenario,
        cell_count: u8,
    }

    async fn handler(State(stub): State<LivenessStub>, Json(req): Json<Value>) -> axum::response::Response {
        use axum::response::IntoResponse;
        let method = req["method"].as_str().unwrap_or("");
        let params = req["params"].as_array().cloned().unwrap_or_default();
        let id = req["id"].clone();
        match method {
            "get_blockchain_info" => Json(json!({"jsonrpc":"2.0","id":id,"result":{
                "chain": faucet::pudge::PUDGE_CHAIN_NAME, "alerts": [], "difficulty": "0x1", "epoch": "0x1",
                "is_initial_block_download": false, "median_time": "0x1"
            }})).into_response(),
            "get_block_hash" => Json(json!({"jsonrpc":"2.0","id":id,"result": faucet::pudge::PUDGE_GENESIS_HASH})).into_response(),
            "get_block_by_number" => Json(json!({"jsonrpc":"2.0","id":id,"result": liveness_stub_genesis()})).into_response(),
            "get_indexer_tip" => Json(json!({"jsonrpc":"2.0","id":id,"result": {
                "block_hash": format!("0x{}", "11".repeat(32)), "block_number": "0x1000"
            }})).into_response(),
            "get_cells" => {
                let lock_script = params[0]["script"].clone();
                let objects: Vec<Value> = (0..stub.cell_count)
                    .map(|i| json!({
                        "block_number": "0x10",
                        "out_point": {"index": "0x0", "tx_hash": format!("0x{}", format!("{:02}", i + 1).repeat(32))},
                        "output": {
                            "capacity": format!("0x{:x}", 100_000u64 * CKB_SHANNONS),
                            "lock": lock_script,
                            "type": null
                        },
                        "output_data": "0x",
                        "tx_index": "0x0"
                    }))
                    .collect();
                Json(json!({"jsonrpc":"2.0","id":id,"result": {"last_cursor": "0x", "objects": objects}})).into_response()
            }
            "get_live_cell" => {
                let n = stub.live_cell_calls.fetch_add(1, Ordering::SeqCst);
                match stub.scenario {
                    LivenessScenario::AllRpcError => Json(json!({"jsonrpc":"2.0","id":id,"error": {"code": -32000, "message": "simulated node outage"}})).into_response(),
                    LivenessScenario::InterleaveErrorAndDead => {
                        if n % 2 == 0 {
                            Json(json!({"jsonrpc":"2.0","id":id,"error": {"code": -32000, "message": "transient RPC error"}})).into_response()
                        } else {
                            Json(json!({"jsonrpc":"2.0","id":id,"result": {"status": "dead", "cell": null}})).into_response()
                        }
                    }
                    LivenessScenario::AllDead => {
                        Json(json!({"jsonrpc":"2.0","id":id,"result": {"status": "dead", "cell": null}})).into_response()
                    }
                }
            }
            _ => Json(json!({"jsonrpc":"2.0","id":id,"error": {"code": -32601, "message": "unknown method"}})).into_response(),
        }
    }

    let stub_state = LivenessStub {
        live_cell_calls: Arc::new(AtomicUsize::new(0)),
        scenario,
        cell_count,
    };
    let calls_handle = stub_state.live_cell_calls.clone();
    let app = Router::new().route("/", post(handler)).with_state(stub_state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });

    let dir = std::env::temp_dir().join(format!("faucet-liveness-scenario-{}-{}", std::process::id(), cell_count));
    std::fs::create_dir_all(&dir).unwrap();
    let secrets = write_secrets(
        &dir,
        &format!("ckb-{:?}.json", scenario),
        0o600,
        &json!({"private_key": format!("0x{}", "42".repeat(32)), "address": ""}).to_string(),
    );
    let cfg = faucet::pudge::PudgeConfig {
        rpc: format!("http://{addr}"),
        indexer: format!("http://{addr}"),
        secrets_path: secrets,
        ..Default::default()
    };
    let engine = tokio::task::spawn_blocking(move || PudgeEngine::connect(&cfg))
        .await
        .unwrap()
        .unwrap();
    let db = temp_db(&format!("liveness-scenario-{:?}", scenario));
    let state = test_state(&db, ServiceMode::PudgeReal).await;
    let claims = vec![claim_row(1, "ckb", 10_000, &[0x11; 20])];

    let res = engine.build_tx(&state, &claims).await;
    let calls = calls_handle.load(Ordering::SeqCst);

    handle.abort();
    state.pool.close().await;
    for suffix in ["", "-wal", "-shm"] {
        std::fs::remove_file(format!("{db}{suffix}")).ok();
    }
    std::fs::remove_dir_all(&dir).ok();
    (res, calls)
}

#[tokio::test]
async fn engine_aborts_candidate_scan_after_consecutive_rpc_failures() {
    let (res, calls) = run_ckb_liveness_scenario(LivenessScenario::AllRpcError, 10).await;
    let err = res.unwrap_err();
    assert!(
        err.to_string().contains("consecutive get_live_cell RPC failures"),
        "expected early circuit-break error, got: {err}"
    );
    assert_eq!(calls, 3, "must abort after 3 consecutive RPC failures instead of scanning all 10 cells");
}

#[tokio::test]
async fn interleaved_dead_cells_reset_rpc_failure_streak_without_false_outage_label() {
    // Pattern: err, dead, err, dead, err, dead, err (7 checks total).
    // Dead cells are successful RPC responses, so they MUST reset the
    // consecutive RPC error streak (never reaches 3 -> scans all 7 cells).
    let (res, calls) = run_ckb_liveness_scenario(LivenessScenario::InterleaveErrorAndDead, 7).await;
    assert_eq!(calls, 7, "interleaved dead cells reset streak; must scan all 7 candidates without early abort");
    let err = res.unwrap_err();
    assert!(
        err.to_string().contains("4 RPC errors") && !err.to_string().contains("consecutive get_live_cell RPC failures"),
        "expected non-consecutive verification failure summary, got: {err}"
    );
}

#[tokio::test]
async fn all_dead_candidates_with_zero_rpc_errors_return_ok_none_not_node_outage() {
    let (res, calls) = run_ckb_liveness_scenario(LivenessScenario::AllDead, 5).await;
    assert_eq!(calls, 5, "all 5 dead candidates checked");
    let built = res.expect("all-dead cells are normal insufficient spendable inventory, not an error");
    assert!(built.is_none(), "claims stay queued via Ok(None) when every candidate is dead");
}
