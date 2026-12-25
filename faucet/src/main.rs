//! Faucet server: real Pudge intake API + batch sender.
//!
//! Standard / release builds (default, `--features` empty) ONLY run real
//! Pudge mode — there is no mock fallback:
//!   faucet --db PATH (dedicated, non-mock database)
//!          --pudge-secrets PATH        (JSON key file, chmod 600, gitignored)
//!          [--real-cwbtc --pudge-cwbtc-secrets PATH]  (dual-asset mode)
//!          [--addr HOST:PORT] [--no-sender]
//!          [--pudge-rpc URL]           (default https://testnet.ckb.dev)
//!          [--pudge-indexer URL]       (default https://testnet.ckb.dev/indexer)
//!          [--pudge-max-fee-ckb X]     (default 0.01)
//!          [--pudge-confirmations N]   (default 4)
//!
//! `--real-ckb` / `FAUCET_REAL_CKB=true` is still accepted for compatibility
//! with existing runbooks; omitting it no longer selects a mock sender.
//! Missing `--db`, missing key files, a legacy mock database or a non-Pudge
//! node refuses startup with a non-zero exit.
//!
//! Configuration precedence: CLI flags > `FAUCET_*` env vars > defaults
//! (see `faucet::config` and `faucet/README.md`).
//!
//! Real mode gates the RPC to Pudge by chain name AND genesis hash before
//! construction and again before every broadcast, sends only confirmed live
//! cells of the configured hot wallet(s), and never touches an asset that
//! is not enabled (intake rejects disabled assets with 503).
//!
//! Local simulation (`--features local-mock` only) keeps the legacy default
//! mock sender, `--mock-*` flags and `FAUCET_MOCK_*` env vars for offline
//! tests and page regression; it is never compiled into release images.

mod monitor_api;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use faucet::config::{usage, FaucetConfig};
#[cfg(feature = "local-mock")]
use faucet::mock_engine::{seed_mock_inputs, MockEngine};
use faucet::pudge::PudgeNode;
use faucet::pudge_cwbtc::PudgeRealEngine;
use faucet::routes::router_with_proxy_hops;
#[cfg(feature = "local-mock")]
use faucet::sender::LocalNode;
use faucet::sender::Sender;
#[cfg(feature = "local-mock")]
use faucet::SENDER_MODE_MOCK;
use faucet::{
    claim_sender_mode, FaucetState, QuotaConfig, ServiceMode, SENDER_MODE_PUDGE_REAL,
};

use tracing::info;

const DEFAULT_LOG_FILTER: &str = "faucet=info";

fn build_env_filter(raw: Option<&str>) -> tracing_subscriber::EnvFilter {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => tracing_subscriber::EnvFilter::try_new(spec).unwrap_or_else(|e| {
            eprintln!(
                "faucet warning: invalid RUST_LOG={spec:?} ({e}); falling back to {DEFAULT_LOG_FILTER}"
            );
            tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER)
        }),
        None => tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER),
    }
}

fn init_logging() {
    let raw = std::env::var("RUST_LOG").ok();
    let env_filter = build_env_filter(raw.as_deref());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .with_ansi(std::io::stdout().is_terminal())
        .try_init();
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("faucet startup error: {e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let resolved = FaucetConfig::from_args_and_env(std::env::args().skip(1).collect())?;
    if resolved.help {
        println!("{}", usage());
        return Ok(());
    }
    init_logging();
    let db = &resolved.db;
    let addr = &resolved.addr;
    let sender_on = resolved.sender_on;
    let mut cfg = resolved.sender.clone();
    #[cfg(feature = "local-mock")]
    let seed = &resolved.mock_seed;
    #[cfg(feature = "local-mock")]
    let ckb_inputs = resolved.mock_ckb_inputs;
    #[cfg(feature = "local-mock")]
    let cwbtc_inputs = resolved.mock_cwbtc_inputs;
    let real_ckb = resolved.real_ckb;
    let real_cwbtc = resolved.real_cwbtc;
    let pudge = &resolved.pudge;
    let cwbtc_pudge = resolved.cwbtc_pudge_config();

    #[cfg(not(feature = "local-mock"))]
    let mode = ServiceMode::PudgeReal;
    #[cfg(feature = "local-mock")]
    let mode = if real_ckb {
        ServiceMode::PudgeReal
    } else {
        ServiceMode::Mock
    };
    // Real mode talks to a remote node: default to a 10 s poll unless the
    // operator set --sender-poll-ms (review finding F2: the mock 500 ms
    // default would rescan the whole wallet every tick).
    if real_ckb && !resolved.poll_explicit {
        cfg.poll_interval = std::time::Duration::from_secs(10);
    }
    let mut state = FaucetState::new_with_mode(db, QuotaConfig::default(), mode).await?;
    if real_ckb {
        // Connect + gate the node and load key file(s) up front so wallet
        // separation (cWBTC wallet != CKB wallet) and 0600 permissions are
        // enforced even in intake-only (--no-sender) real mode.
        // Cache the resolved sighash cell dep next to the DB on the persistent
        // volume so warm restarts skip re-downloading the ~2.3 MB genesis block.
        let cell_dep_cache = PathBuf::from(format!("{db}.pudge-cell-dep.json"));
        let engine = PudgeRealEngine::connect_with_cell_dep_cache(
            pudge,
            if real_cwbtc { Some(&cwbtc_pudge) } else { None },
            Some(&cell_dep_cache),
        )
        .map_err(|e| format!("real Pudge mode: cannot connect/gate node: {e}"))?;
        // Claim the dedicated DB for real Pudge mode even under --no-sender,
        // so restarting this same DB with the sender enabled recognizes it
        // as a real-mode database (while mock DBs are refused up front).
        claim_sender_mode(&state.pool, SENDER_MODE_PUDGE_REAL).await?;
        if real_cwbtc {
            Arc::get_mut(&mut state)
                .expect("state is not shared before startup")
                .cwbtc_real = true;
        }
        if sender_on {
            let ckb_wallet = engine.ckb_wallet_address();
            let cwbtc_wallet = engine.cwbtc_wallet_address();
            let node = Arc::new(PudgeNode::from_rpc(engine.rpc_url())?);
            let sender = Arc::new(Sender::new(
                state.clone(),
                node,
                Arc::new(engine),
                cfg.clone(),
            ));
            tokio::spawn(async move { sender.run().await });
            match cwbtc_wallet {
                Some(cwbtc_wallet) => info!(
                    rpc = %pudge.rpc,
                    max_recipients = cfg.max_recipients,
                    poll_ms = cfg.poll_interval.as_millis() as u64,
                    ckb_wallet = %ckb_wallet,
                    cwbtc_wallet = %cwbtc_wallet,
                    min_confirmations = pudge.min_confirmations,
                    "faucet REAL Pudge CKB + cWBTC sender enabled"
                ),
                None => info!(
                    rpc = %pudge.rpc,
                    max_recipients = cfg.max_recipients,
                    poll_ms = cfg.poll_interval.as_millis() as u64,
                    max_fee_shannons = pudge.max_fee_shannons,
                    min_confirmations = pudge.min_confirmations,
                    wallet = %ckb_wallet,
                    "faucet REAL Pudge CKB sender enabled"
                ),
            }
        } else {
            info!(
                mode = mode.as_str(),
                real_assets = if real_cwbtc { "ckb,cwbtc" } else { "ckb" },
                "faucet sender DISABLED (--no-sender): intake-only mode"
            );
        }
    } else if sender_on {
        #[cfg(not(feature = "local-mock"))]
        unreachable!("standard build always sets real_ckb = true");
        #[cfg(feature = "local-mock")]
        {
            claim_sender_mode(&state.pool, SENDER_MODE_MOCK).await?;
            seed_mock_inputs(&state, seed, ckb_inputs, cwbtc_inputs).await?;
            let node = Arc::new(LocalNode::new(cfg.confirm_after));
            let sender = Arc::new(Sender::new(
                state.clone(),
                node,
                Arc::new(MockEngine::new()),
                cfg.clone(),
            ));
            tokio::spawn(async move { sender.run().await });
            info!(
                max_recipients = cfg.max_recipients,
                poll_ms = cfg.poll_interval.as_millis() as u64,
                confirm_after_ms = cfg.confirm_after.as_millis() as u64,
                seed = %seed,
                ckb_inputs,
                cwbtc_inputs,
                "faucet mock sender enabled"
            );
        }
    } else {
        #[cfg(not(feature = "local-mock"))]
        unreachable!("standard build always sets real_ckb = true");
        #[cfg(feature = "local-mock")]
        info!(
            mode = mode.as_str(),
            "faucet sender DISABLED (--no-sender): intake-only mode"
        );
    }
    let app = router_with_proxy_hops(state.clone(), resolved.trusted_proxy_hops);
    let app = monitor_api::attach(app, state.pool.clone(), resolved.stats_enabled, resolved.trusted_proxy_hops);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!(
        addr = %addr,
        db = %db,
        trusted_proxy_hops = resolved.trusted_proxy_hops,
        "faucet intake listening"
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    Ok(())
}

/// Resolve on SIGINT (Ctrl+C) or SIGTERM (`docker compose stop`) so in-flight
/// short HTTP requests can finish before the process exits (within Compose's
/// `stop_grace_period: 30s`).
async fn shutdown_signal() {
    let ctrl_c = async {
        match tokio::signal::ctrl_c().await {
            Ok(()) => Ok(()),
            Err(e) => Err(format!("SIGINT handler registration failed: {e}")),
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => match sig.recv().await {
                Some(_) => Ok(()),
                None => Err("SIGTERM stream closed unexpectedly".to_string()),
            },
            Err(e) => Err(format!("SIGTERM handler registration failed: {e}")),
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<Result<(), String>>();
    shutdown_signal_from(ctrl_c, terminate).await;
}

/// Compose two shutdown signal futures. An error in registering (or receiving
/// from) one handler must NEVER complete that branch immediately: an async
/// block returning early on `if let Ok`/`let _ =` would make `tokio::select!`
/// treat handler-registration failure as a shutdown signal and stop the
/// service right after startup. Instead log and pend forever on the broken
/// branch so the other signal handler keeps working.
async fn shutdown_signal_from<C, T>(ctrl_c: C, terminate: T)
where
    C: std::future::Future<Output = Result<(), String>>,
    T: std::future::Future<Output = Result<(), String>>,
{
    let ctrl_c = async move {
        match ctrl_c.await {
            Ok(()) => {}
            Err(e) => {
                tracing::error!(error = %e, "SIGINT shutdown trigger unavailable; continuing with other signals");
                std::future::pending::<()>().await;
            }
        }
    };
    let terminate = async move {
        match terminate.await {
            Ok(()) => {}
            Err(e) => {
                tracing::error!(error = %e, "SIGTERM shutdown trigger unavailable; continuing with other signals");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    info!("faucet shutdown signal received; draining in-flight HTTP requests");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_env_filter_handles_missing_empty_and_invalid_values() {
        for raw in [None, Some(""), Some("   "), Some("faucet=not_a_level[")] {
            let filter = build_env_filter(raw);
            assert_eq!(filter.to_string(), DEFAULT_LOG_FILTER);
        }
        assert_eq!(build_env_filter(Some("faucet=debug")).to_string(), "faucet=debug");
    }

    #[tokio::test]
    async fn shutdown_signal_registration_errors_never_trigger_immediate_shutdown() {
        use std::time::Duration;

        // Both handlers fail to register: combined future must stay pending.
        let both_err = shutdown_signal_from(
            async { Err("sigint err".to_string()) },
            async { Err("sigterm err".to_string()) },
        );
        assert!(tokio::time::timeout(Duration::from_millis(60), both_err).await.is_err());

        // One fails immediately, other is still listening: must NOT shut down.
        let one_err_one_pending = shutdown_signal_from(
            async { Err("sigterm err".to_string()) },
            std::future::pending::<Result<(), String>>(),
        );
        assert!(tokio::time::timeout(Duration::from_millis(60), one_err_one_pending)
            .await
            .is_err());

        // One fails, other later receives signal: must still shut down cleanly.
        let one_err_one_signal = shutdown_signal_from(
            async { Err("sigterm err".to_string()) },
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(())
            },
        );
        assert!(tokio::time::timeout(Duration::from_secs(2), one_err_one_signal)
            .await
            .is_ok());
    }
}

