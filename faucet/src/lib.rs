//! Faucet intake service: dual-asset claim API backed by a SQLite queue.
//!
//! Scope (docs/architecture.md §3/§4/§6): accept claims, check quotas and
//! occupy them in one serializable short write transaction, expose claim
//! status. The sender (`sender`) batches queued claims per asset through
//! the real Pudge engines (`pudge`, `pudge_cwbtc`) and drives them
//! `queued -> batched -> broadcast -> confirmed` against the gated Pudge
//! node; the deterministic mock engine (`mock_engine` + `LocalNode`) is
//! compiled only with `--features local-mock`.
//!
//! Quotas (architecture §3):
//!   CKB   — amounts {10_000, 100_000, 300_000} CKB; per-lock natural month
//!           (Asia/Shanghai, fixed UTC+8) 300_000 CKB; per-IP rolling 24h
//!           600_000 CKB.
//!   cWBTC — single amount 100 cWBTC (8 decimals, stored as 10_000_000_000
//!           base units); per-address cooldown 10 min; per-IP cooldown 60 s;
//!           rolling 24h: 3 per address, 30 per IP, 200 global.
//!
//! Sender integration: `status` carries queued/batched/broadcast/confirmed,
//! `batch_id` references `batches` (migration 2), and `sender::Sender` is the
//! batching loop entry point used by `main` (disable with `--no-sender`).
//!
//! Service mode: standard/release builds run `ServiceMode::PudgeReal`
//! exclusively — it accepts CKB claims, plus cWBTC claims only when a
//! dedicated cWBTC hot-wallet key file (`cwbtc_real`) is configured. Real
//! mode labels the network as `ckb_testnet` for the UI, and its sender
//! database must be a dedicated file claimed by the mode guard
//! (`claim_sender_mode`) so legacy mock inventory and real sends never mix.
//! `ServiceMode::Mock` and `mock_engine` are compiled only with the
//! non-default `local-mock` feature.

pub mod address;
pub mod bech32;
pub mod config;
pub mod engine;
pub mod inventory;
#[cfg(feature = "local-mock")]
pub mod mock_engine;
pub mod pudge;
pub mod pudge_cwbtc;
pub mod routes;
pub mod sender;
pub mod static_files;

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use address::{parse_pudge_address, LockScript};
use serde::{Deserialize, Serialize};
use sqlx::pool::PoolConnection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{FromRow, Row, SqliteConnection, SqlitePool};

pub const CWBTC_BASE_UNIT: i64 = 100_000_000; // 1 cWBTC = 10^8 base units
pub const CWBTC_CLAIM_BASE: i64 = 100 * CWBTC_BASE_UNIT;
const CKB_AMOUNTS: [i64; 3] = [10_000, 100_000, 300_000];
const DAY: i64 = 86_400;

/// Quota policy, defaults straight from docs/architecture.md §3. Injectable for tests.
#[derive(Debug, Clone)]
pub struct QuotaConfig {
    pub ckb_monthly_per_lock: i64, // CKB units per natural month (Beijing) per lock
    pub ckb_ip_24h: i64,           // CKB units per rolling 24h per IP
    pub cwbtc_address_cooldown: i64,
    pub cwbtc_ip_cooldown: i64,
    pub cwbtc_addr_24h: i64, // claims per rolling 24h per lock
    pub cwbtc_ip_24h: i64,   // claims per rolling 24h per IP
    pub cwbtc_global_24h: i64,
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            ckb_monthly_per_lock: 300_000,
            ckb_ip_24h: 600_000,
            cwbtc_address_cooldown: 600,
            cwbtc_ip_cooldown: 60,
            cwbtc_addr_24h: 3,
            cwbtc_ip_24h: 30,
            cwbtc_global_24h: 200,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Asset {
    Ckb,
    Cwbtc,
}

impl Asset {
    pub fn parse(s: &str) -> Result<Self, SubmitError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ckb" => Ok(Asset::Ckb),
            "cwbtc" => Ok(Asset::Cwbtc),
            other => Err(SubmitError::InvalidAsset(other.to_string())),
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Asset::Ckb => "ckb",
            Asset::Cwbtc => "cwbtc",
        }
    }
}

/// A claim as stored in the queue.
#[derive(Debug, Clone, FromRow, Serialize)]
pub struct ClaimRow {
    pub id: i64,
    pub asset: String,
    pub request_id: String,
    pub address: String,
    pub lock_code_hash: Vec<u8>,
    pub lock_hash_type: i64,
    pub lock_args: Vec<u8>,
    pub amount_base: i64,
    pub source_ip: String,
    pub status: String,
    pub created_at: i64,
    pub batch_id: Option<i64>,
}

/// A public claim history row joined with its batch metadata, if any.
#[derive(Debug, Clone, FromRow)]
pub struct HistoryRow {
    pub id: i64,
    pub asset: String,
    pub address: String,
    pub amount_base: i64,
    pub status: String,
    pub created_at: i64,
    pub tx_hash: Option<String>,
    pub batch_status: Option<String>,
    pub rejected_at: Option<i64>,
    pub confirmed_at: Option<i64>,
}

/// Validated submission parameters.
pub struct NewClaim {
    pub asset: Asset,
    pub address: String,
    pub lock: LockScript,
    pub amount_base: i64,
    pub request_id: String,
}

impl NewClaim {
    pub fn validate(asset: &str, address: &str, amount: &serde_json::Value, request_id: &str) -> Result<Self, SubmitError> {
        let asset = Asset::parse(asset)?;
        let request_id = request_id.trim();
        if request_id.is_empty() || request_id.len() > 128 {
            return Err(SubmitError::InvalidRequestId(request_id.to_string()));
        }
        let lock = parse_pudge_address(address.trim())
            .map_err(SubmitError::InvalidAddress)?;
        // cWBTC 首版只收 Pudge 标准 secp256k1-blake160 sighash 地址
        // （正确 code_hash、hash_type=type、20 字节 args；legacy/CKB2021
        // 等价编码均可）。CKB 资产维持更宽的接受范围（architecture §3）。
        if asset == Asset::Cwbtc && !lock.is_standard_sighash() {
            return Err(SubmitError::InvalidAddress(
                "cwbtc requires a standard secp256k1-blake160 sighash address".into(),
            ));
        }
        // Exact integers only: JSON integer or a string of ASCII digits.
        let amount_units: i64 = match amount {
            serde_json::Value::Number(n) => n
                .as_i64()
                .ok_or_else(|| SubmitError::InvalidAmount("amount must be an integer".into()))?,
            serde_json::Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s
                .parse::<i64>()
                .map_err(|_| SubmitError::InvalidAmount("amount out of range".into()))?,
            _ => return Err(SubmitError::InvalidAmount("amount must be an integer".into())),
        };
        let amount_base = match asset {
            Asset::Ckb => {
                if !CKB_AMOUNTS.contains(&amount_units) {
                    return Err(SubmitError::InvalidAmount(format!(
                        "CKB amount must be one of {CKB_AMOUNTS:?} CKB"
                    )));
                }
                amount_units
            }
            Asset::Cwbtc => {
                if amount_units != 100 {
                    return Err(SubmitError::InvalidAmount(
                        "cWBTC amount must be exactly 100".into(),
                    ));
                }
                CWBTC_CLAIM_BASE
            }
        };
        Ok(NewClaim {
            asset,
            address: address.trim().to_string(),
            lock,
            amount_base,
            request_id: request_id.to_string(),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SubmitError {
    #[error("invalid asset: {0}")]
    InvalidAsset(String),
    #[error("invalid address: {0}")]
    InvalidAddress(String),
    #[error("invalid amount: {0}")]
    InvalidAmount(String),
    #[error("invalid request_id: {0:?}")]
    InvalidRequestId(String),
    #[error("request conflict: request_id already used with different parameters")]
    Conflict,
    #[error("quota exceeded: {0}")]
    QuotaExceeded(&'static str),
    #[error("asset unavailable in current service mode: {0}")]
    AssetUnavailable(&'static str),
    #[error(transparent)]
    Internal(#[from] sqlx::Error),
}

pub type SubmitResult<T> = Result<T, SubmitError>;

/// How the service runs. Standard builds only ever construct
/// `ServiceMode::PudgeReal`; `Mock` exists only with `--features local-mock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServiceMode {
    #[cfg(feature = "local-mock")]
    #[default]
    Mock,
    #[cfg_attr(not(feature = "local-mock"), default)]
    PudgeReal,
}

impl ServiceMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            #[cfg(feature = "local-mock")]
            ServiceMode::Mock => "mock",
            ServiceMode::PudgeReal => "pudge-real",
        }
    }
    /// Network label for the claim page / API. Real mode only ever reports
    /// the actual Pudge network for actually confirmed transactions.
    pub fn network_label(&self) -> &'static str {
        match self {
            #[cfg(feature = "local-mock")]
            ServiceMode::Mock => "local-mock",
            ServiceMode::PudgeReal => "ckb_testnet",
        }
    }
}

pub struct FaucetState {
    pub pool: SqlitePool,
    /// Injectable clock (unix seconds) so tests can verify quota windows.
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub quotas: QuotaConfig,
    /// Service mode: real Pudge mode takes CKB claims and, when
    /// `cwbtc_real` is set, cWBTC claims as well.
    pub mode: ServiceMode,
    /// Whether the real Pudge mode has a dedicated cWBTC hot wallet
    /// configured. Always false in mock mode.
    pub cwbtc_real: bool,
}

fn system_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub async fn connect(db: &str) -> Result<SqlitePool, sqlx::Error> {
    let opts = SqliteConnectOptions::new()
        .filename(db)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Full)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        // Headroom over sqlx's default 10: a burst of writers holding pooled
        // connections while waiting on SQLite's single writer lock must not
        // starve WAL read-only GETs of pooled connections. SQLite still runs
        // at most one writer at a time.
        .max_connections(32)
        // Fail fast instead of sqlx's default 30s pool queue when overloaded.
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect_with(opts)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// IP identity used for per-IP quotas and `source_ip` persistence. IPv4 is
/// stored as its canonical address; IPv6 is aggregated to its /64 network
/// prefix so one subscriber prefix cannot mint billions of per-IP buckets
/// (and stored rows keep less precise location data).
pub fn quota_ip_key(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4).to_string(),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0).to_string()
        }
    }
}

impl FaucetState {
    pub async fn new(db: &str, quotas: QuotaConfig) -> Result<Arc<Self>, sqlx::Error> {
        Self::new_with_mode(db, quotas, ServiceMode::default()).await
    }

    pub async fn new_with_mode(
        db: &str,
        quotas: QuotaConfig,
        mode: ServiceMode,
    ) -> Result<Arc<Self>, sqlx::Error> {
        Ok(Arc::new(Self {
            pool: connect(db).await?,
            now: Arc::new(system_now),
            quotas,
            mode,
            cwbtc_real: false,
        }))
    }

    /// Enable real cWBTC intake/labeling for a dual-asset PudgeReal instance
    /// whose dedicated cWBTC hot wallet has been verified.
    pub fn with_cwbtc_real(mut self, enabled: bool) -> Self {
        self.cwbtc_real = enabled && self.mode == ServiceMode::PudgeReal;
        self
    }
}

/// [start, end) of the Asia/Shanghai natural month containing `now` (fixed UTC+8).
pub fn beijing_month_range(now: i64) -> (i64, i64) {
    let t = now + 8 * 3600;
    let days = t.div_euclid(86_400);
    let (y, m, _) = civil_from_days(days);
    let start = days_from_civil(y, m, 1) * 86_400 - 8 * 3600;
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    let end = days_from_civil(ny, nm, 1) * 86_400 - 8 * 3600;
    (start, end)
}

/// Howard Hinnant's civil calendar algorithms (public domain).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Cancellation-safe `BEGIN IMMEDIATE` write transaction on a pooled SQLite
/// connection (architecture §4).
///
/// `Pool::begin_with("BEGIN IMMEDIATE")` is not cancellation-safe on sqlx 0.8:
/// `SqliteTransactionManager::begin` starts the transaction on the worker
/// thread and then awaits `lock_handle()` before `Transaction::begin` can
/// construct the `Transaction` guard. Cancelling the request future in that
/// window returns the pooled connection with the write transaction still open
/// (holding the SQLite write lock and failing subsequent `begin_with` calls
/// with `begin_with at non-zero transaction depth`).
///
/// Acquiring the connection explicitly and marking `close_on_drop` until the
/// transaction has cleanly committed or rolled back guarantees that a dropped
/// future closes the connection (rolling back SQLite) instead of returning a
/// dirty connection to the pool.
pub struct WriteTx {
    conn: PoolConnection<sqlx::Sqlite>,
    finished: bool,
}

impl WriteTx {
    pub async fn begin(pool: &SqlitePool) -> Result<Self, sqlx::Error> {
        let mut tx = Self {
            conn: pool.acquire().await?,
            finished: false,
        };
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *tx).await?;
        Ok(tx)
    }

    pub async fn commit(mut self) -> Result<(), sqlx::Error> {
        sqlx::query("COMMIT").execute(&mut *self).await?;
        self.finished = true;
        Ok(())
    }

    pub async fn rollback(mut self) -> Result<(), sqlx::Error> {
        sqlx::query("ROLLBACK").execute(&mut *self).await?;
        self.finished = true;
        Ok(())
    }
}

impl std::ops::Deref for WriteTx {
    type Target = SqliteConnection;
    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

impl std::ops::DerefMut for WriteTx {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.conn
    }
}

impl Drop for WriteTx {
    fn drop(&mut self) {
        if !self.finished {
            self.conn.close_on_drop();
        }
    }
}

/// Accept a claim: idempotency lookup, quota check and insert happen in one
/// serializable short write transaction (`BEGIN IMMEDIATE`), per architecture §4.
/// Returns the stored row and whether this call was a deduplicated retry.
///
/// The transaction is a cancellation-safe [`WriteTx`]: it commits only after
/// all work succeeded (including the idempotent-retry path, which returns the
/// original row without consuming quota), and rolls back on any error or if
/// the request future is cancelled, so a pooled connection never goes back
/// with an open write transaction.
pub async fn submit_claim(
    state: &FaucetState,
    source: IpAddr,
    claim: NewClaim,
) -> SubmitResult<(ClaimRow, bool)> {
    let now = (state.now)();
    let source_key = quota_ip_key(source);
    let mut tx = WriteTx::begin(&state.pool).await?;
    let result = claim_work(
        &mut tx,
        &claim,
        &source_key,
        now,
        &state.quotas,
        state.mode,
        state.cwbtc_real,
    )
    .await;
    match result {
        Ok(pair) => {
            tx.commit().await?;
            Ok(pair)
        }
        Err(e) => {
            // Ends the transaction (releases the SQLite write lock) before
            // the connection returns to the pool.
            tx.rollback().await?;
            Err(e)
        }
    }
}

async fn claim_work(
    tx: &mut WriteTx,
    claim: &NewClaim,
    source_key: &str,
    now: i64,
    quotas: &QuotaConfig,
    mode: ServiceMode,
    cwbtc_real: bool,
) -> SubmitResult<(ClaimRow, bool)> {
    // 0. Service-mode intake restriction: real Pudge CKB-only mode accepts
    //    CKB claims only; dual-asset real Pudge mode accepts both. cWBTC
    //    claims are never accepted in a mode that cannot send them on-chain.
    if mode == ServiceMode::PudgeReal && claim.asset == Asset::Cwbtc && !cwbtc_real {
        return Err(SubmitError::AssetUnavailable(
            "this faucet runs in real Pudge CKB mode: cWBTC claims are not accepted",
        ));
    }
    // 1. Idempotency: same request_id returns the original row when all
    //    normalized params match; conflicting params are a 409. The retry
    //    path commits normally via the caller, so the transaction always
    //    ends cleanly.
    let existing: Option<ClaimRow> = sqlx::query_as(FIND_BY_REQUEST_ID)
        .bind(&claim.request_id)
        .fetch_optional(&mut **tx)
        .await?;
    if let Some(row) = existing {
        let same = row.asset == claim.asset.as_str()
            && row.lock_code_hash == claim.lock.code_hash
            && row.lock_hash_type == claim.lock.hash_type as i64
            && row.lock_args == claim.lock.args
            && row.amount_base == claim.amount_base;
        return if same {
            Ok((row, true))
        } else {
            Err(SubmitError::Conflict)
        };
    }

    // 2. Quota checks inside the same write transaction (occupation is immediate).
    check_quota(tx, claim, source_key, now, quotas).await?;

    // 3. Insert; the UNIQUE index on request_id is the backstop against
    //    duplicate queueing if a retry races past step 1.
    let id: i64 = sqlx::query(
        "INSERT INTO claims (asset, request_id, address, lock_code_hash, lock_hash_type, \
         lock_args, amount_base, source_ip, status, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'queued', ?)",
    )
    .bind(claim.asset.as_str())
    .bind(&claim.request_id)
    .bind(&claim.address)
    .bind(&claim.lock.code_hash[..])
    .bind(claim.lock.hash_type as i64)
    .bind(&claim.lock.args[..])
    .bind(claim.amount_base)
    .bind(source_key)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .last_insert_rowid();

    let row = sqlx::query_as(FIND_BY_ID).bind(id).fetch_one(&mut **tx).await?;
    Ok((row, false))
}

const FIND_BY_REQUEST_ID: &str =
    "SELECT id, asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, \
     amount_base, source_ip, status, created_at, batch_id FROM claims WHERE request_id = ?";
const FIND_BY_ID: &str =
    "SELECT id, asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, \
     amount_base, source_ip, status, created_at, batch_id FROM claims WHERE id = ?";

/// Quota consumption check for one candidate claim. Runs inside the caller's
/// serializable write transaction; `conn` shares it so the reads are consistent.
async fn check_quota(
    tx: &mut WriteTx,
    claim: &NewClaim,
    source_key: &str,
    now: i64,
    q: &QuotaConfig,
) -> SubmitResult<()> {
    match claim.asset {
        Asset::Ckb => {
            // Natural month (Beijing) per normalized lock.
            let (m_start, m_end) = beijing_month_range(now);
            let month_sum: i64 = sqlx::query(
                "SELECT COALESCE(SUM(amount_base), 0) FROM claims \
                 WHERE asset = 'ckb' AND lock_hash_type = ? AND lock_code_hash = ? AND lock_args = ? \
                 AND created_at >= ? AND created_at < ?",
            )
            .bind(claim.lock.hash_type as i64)
            .bind(&claim.lock.code_hash[..])
            .bind(&claim.lock.args[..])
            .bind(m_start)
            .bind(m_end)
            .fetch_one(&mut **tx)
            .await?
            .get(0);
            if month_sum + claim.amount_base > q.ckb_monthly_per_lock {
                return Err(SubmitError::QuotaExceeded(
                    "ckb monthly limit per address is 300,000 CKB (Beijing natural month)",
                ));
            }
            // Rolling 24h per source IP.
            let ip_sum: i64 = sqlx::query(
                "SELECT COALESCE(SUM(amount_base), 0) FROM claims \
                 WHERE asset = 'ckb' AND source_ip = ? AND created_at > ?",
            )
            .bind(source_key)
            .bind(now - DAY)
            .fetch_one(&mut **tx)
            .await?
            .get(0);
            if ip_sum + claim.amount_base > q.ckb_ip_24h {
                return Err(SubmitError::QuotaExceeded(
                    "ckb rolling 24h limit per IP is 600,000 CKB",
                ));
            }
            Ok(())
        }
        Asset::Cwbtc => {
            let lock = &claim.lock;
            // Per-address cooldown.
            let recent_addr: i64 = sqlx::query(
                "SELECT COUNT(*) FROM claims WHERE asset = 'cwbtc' AND lock_hash_type = ? \
                 AND lock_code_hash = ? AND lock_args = ? AND created_at > ?",
            )
            .bind(lock.hash_type as i64)
            .bind(&lock.code_hash[..])
            .bind(&lock.args[..])
            .bind(now - q.cwbtc_address_cooldown)
            .fetch_one(&mut **tx)
            .await?
            .get(0);
            if recent_addr > 0 {
                return Err(SubmitError::QuotaExceeded(
                    "cwbtc per-address cooldown is 10 minutes",
                ));
            }
            // Per-IP cooldown.
            let recent_ip: i64 = sqlx::query(
                "SELECT COUNT(*) FROM claims WHERE asset = 'cwbtc' AND source_ip = ? AND created_at > ?",
            )
            .bind(source_key)
            .bind(now - q.cwbtc_ip_cooldown)
            .fetch_one(&mut **tx)
            .await?
            .get(0);
            if recent_ip > 0 {
                return Err(SubmitError::QuotaExceeded("cwbtc per-IP cooldown is 60 seconds"));
            }
            // Rolling 24h windows.
            let addr_24h: i64 = sqlx::query(
                "SELECT COUNT(*) FROM claims WHERE asset = 'cwbtc' AND lock_hash_type = ? \
                 AND lock_code_hash = ? AND lock_args = ? AND created_at > ?",
            )
            .bind(lock.hash_type as i64)
            .bind(&lock.code_hash[..])
            .bind(&lock.args[..])
            .bind(now - DAY)
            .fetch_one(&mut **tx)
            .await?
            .get(0);
            if addr_24h + 1 > q.cwbtc_addr_24h {
                return Err(SubmitError::QuotaExceeded(
                    "cwbtc rolling 24h limit per address is 3 claims",
                ));
            }
            let ip_24h: i64 = sqlx::query(
                "SELECT COUNT(*) FROM claims WHERE asset = 'cwbtc' AND source_ip = ? AND created_at > ?",
            )
            .bind(source_key)
            .bind(now - DAY)
            .fetch_one(&mut **tx)
            .await?
            .get(0);
            if ip_24h + 1 > q.cwbtc_ip_24h {
                return Err(SubmitError::QuotaExceeded(
                    "cwbtc rolling 24h limit per IP is 30 claims",
                ));
            }
            let global_24h: i64 = sqlx::query(
                "SELECT COUNT(*) FROM claims WHERE asset = 'cwbtc' AND created_at > ?",
            )
            .bind(now - DAY)
            .fetch_one(&mut **tx)
            .await?
            .get(0);
            if global_24h + 1 > q.cwbtc_global_24h {
                return Err(SubmitError::QuotaExceeded(
                    "cwbtc rolling 24h global limit is 200 claims",
                ));
            }
            Ok(())
        }
    }
}

/// Fetch one claim by id (extension point: status transitions read this too).
pub async fn get_claim(state: &FaucetState, id: i64) -> SubmitResult<Option<ClaimRow>> {
    Ok(sqlx::query_as(
        "SELECT id, asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, \
         amount_base, source_ip, status, created_at, batch_id FROM claims WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?)
}

/// Fixed SQL branch for global claim history keyset pagination so SQLite always
/// chooses either the primary-key rowid range scan or `idx_claims_asset_id`.
pub fn claim_history_sql(has_asset: bool, has_before: bool) -> &'static str {
    match (has_asset, has_before) {
        (false, false) => {
            "SELECT c.id, c.asset, c.address, c.amount_base, c.status, c.created_at, \
             b.tx_hash, b.status AS batch_status, b.rejected_at, b.confirmed_at \
             FROM claims c \
             LEFT JOIN batches b ON b.id = c.batch_id \
             ORDER BY c.id DESC \
             LIMIT ?"
        }
        (false, true) => {
            "SELECT c.id, c.asset, c.address, c.amount_base, c.status, c.created_at, \
             b.tx_hash, b.status AS batch_status, b.rejected_at, b.confirmed_at \
             FROM claims c \
             LEFT JOIN batches b ON b.id = c.batch_id \
             WHERE c.id < ? \
             ORDER BY c.id DESC \
             LIMIT ?"
        }
        (true, false) => {
            "SELECT c.id, c.asset, c.address, c.amount_base, c.status, c.created_at, \
             b.tx_hash, b.status AS batch_status, b.rejected_at, b.confirmed_at \
             FROM claims c \
             LEFT JOIN batches b ON b.id = c.batch_id \
             WHERE c.asset = ? \
             ORDER BY c.id DESC \
             LIMIT ?"
        }
        (true, true) => {
            "SELECT c.id, c.asset, c.address, c.amount_base, c.status, c.created_at, \
             b.tx_hash, b.status AS batch_status, b.rejected_at, b.confirmed_at \
             FROM claims c \
             LEFT JOIN batches b ON b.id = c.batch_id \
             WHERE c.asset = ? AND c.id < ? \
             ORDER BY c.id DESC \
             LIMIT ?"
        }
    }
}

/// List global claim history in descending `id` order, optionally filtered by
/// `asset` and bounded by `id < before`. Returns at most `limit` rows; callers
/// doing keyset pagination pass `limit + 1` to detect whether another page exists.
pub async fn list_claim_history(
    state: &FaucetState,
    asset: Option<Asset>,
    before: Option<i64>,
    limit: u32,
) -> SubmitResult<Vec<HistoryRow>> {
    let sql = claim_history_sql(asset.is_some(), before.is_some());
    let limit = i64::from(limit);
    let rows = match (asset, before) {
        (None, None) => sqlx::query_as(sql)
            .bind(limit)
            .fetch_all(&state.pool)
            .await?,
        (None, Some(b)) => sqlx::query_as(sql)
            .bind(b)
            .bind(limit)
            .fetch_all(&state.pool)
            .await?,
        (Some(a), None) => sqlx::query_as(sql)
            .bind(a.as_str())
            .bind(limit)
            .fetch_all(&state.pool)
            .await?,
        (Some(a), Some(b)) => sqlx::query_as(sql)
            .bind(a.as_str())
            .bind(b)
            .bind(limit)
            .fetch_all(&state.pool)
            .await?,
    };
    Ok(rows)
}

/// Pending work for the sender task: queued claims, oldest first.
pub async fn pending_claims(state: &FaucetState) -> SubmitResult<Vec<ClaimRow>> {
    Ok(sqlx::query_as(
        "SELECT id, asset, request_id, address, lock_code_hash, lock_hash_type, lock_args, \
         amount_base, source_ip, status, created_at, batch_id FROM claims WHERE status = 'queued' ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await?)
}

// ---------------------------------------------------------------------------
// Sender mode guard (migration 0004): a database is either a local-mock
// sender DB or a real Pudge CKB sender DB, never both.
// ---------------------------------------------------------------------------

pub const META_SENDER_MODE: &str = "sender_mode";
/// Mode marker value for the real Pudge CKB sender.
pub const SENDER_MODE_PUDGE_REAL: &str = "pudge-ckb-real";
/// Mode marker value for the local mock sender.
pub const SENDER_MODE_MOCK: &str = "mock";

#[derive(Debug, thiserror::Error)]
pub enum ModeError {
    #[error("database sender mode conflict: already claimed for {existing:?}, refusing {requested:?}")]
    Conflict {
        existing: String,
        requested: String,
    },
    #[error("database already holds mock input inventory ({0} mock_inputs rows); refusing real Pudge CKB mode")]
    MockInventory(i64),
    #[error("database already holds {0} claim/batch rows from another service mode; refusing real Pudge CKB mode on a foreign database")]
    ForeignRows(i64),
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
}

/// The sender mode marker stored in `meta`, if any.
pub async fn sender_mode(pool: &SqlitePool) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM meta WHERE key = ?")
        .bind(META_SENDER_MODE)
        .fetch_optional(pool)
        .await
}

/// Claim this database for `requested` sender mode, refusing any mix:
/// real mode additionally refuses a database that already holds mock input
/// inventory (a mock sender DB), and any database already claimed for the
/// other mode is refused in both directions. Idempotent for same-mode claims.
pub async fn claim_sender_mode(pool: &SqlitePool, requested: &str) -> Result<(), ModeError> {
    if requested == SENDER_MODE_PUDGE_REAL {
        let mock_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mock_inputs")
            .fetch_one(pool)
            .await?;
        if mock_rows > 0 {
            return Err(ModeError::MockInventory(mock_rows));
        }
        // Foreign database: without a stored marker, real mode refuses any
        // DB that already holds claim/batch rows — e.g. a mock-era
        // intake-only database (--no-sender seeds neither the marker nor
        // mock inventory, so the checks above alone would pass it).
        let existing: Option<String> =
            sqlx::query_scalar("SELECT value FROM meta WHERE key = ?")
                .bind(META_SENDER_MODE)
                .fetch_optional(pool)
                .await?;
        if existing.is_none() {
            let rows: i64 = sqlx::query_scalar(
                "SELECT (SELECT COUNT(*) FROM claims) + (SELECT COUNT(*) FROM batches)",
            )
            .fetch_one(pool)
            .await?;
            if rows > 0 {
                return Err(ModeError::ForeignRows(rows));
            }
        }
    }
    let mut tx = WriteTx::begin(pool).await?;
    let result = async {
        let existing: Option<String> =
            sqlx::query_scalar("SELECT value FROM meta WHERE key = ?")
                .bind(META_SENDER_MODE)
                .fetch_optional(&mut *tx)
                .await?;
        match existing {
            None => {
                sqlx::query("INSERT INTO meta (key, value) VALUES (?, ?)")
                    .bind(META_SENDER_MODE)
                    .bind(requested)
                    .execute(&mut *tx)
                    .await?;
            }
            Some(value) if value == requested => {}
            Some(existing) => {
                return Err(ModeError::Conflict {
                    existing,
                    requested: requested.to_string(),
                })
            }
        }
        Ok::<_, ModeError>(())
    }
    .await;
    match result {
        Ok(()) => {
            tx.commit().await?;
            Ok(())
        }
        Err(e) => {
            let _ = tx.rollback().await;
            Err(e)
        }
    }
}
