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
        let engine = PudgeRealEngine::connect(
            pudge,
            if real_cwbtc { Some(&cwbtc_pudge) } else { None },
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
            let node = Arc::new(PudgeNode::from_rpc(engine.rpc_url()));
            let sender = Arc::new(Sender::new(
                state.clone(),
                node,
                Arc::new(engine),
                cfg.clone(),
            ));
            tokio::spawn(async move { sender.run().await });
            match cwbtc_wallet {
                Some(cwbtc_wallet) => println!(
                    "faucet REAL Pudge CKB + cWBTC sender enabled (rpc {}, max {}/batch, \
                     poll {:?}, ckb_wallet {}, cwbtc_wallet {}, min confirmations {})",
                    pudge.rpc, cfg.max_recipients, cfg.poll_interval, ckb_wallet, cwbtc_wallet,
                    pudge.min_confirmations,
                ),
                None => println!(
                    "faucet REAL Pudge CKB sender enabled (rpc {}, max {}/batch, poll {:?}, \
                     max fee {} shannons, min confirmations {}, wallet {})",
                    pudge.rpc, cfg.max_recipients, cfg.poll_interval, pudge.max_fee_shannons,
                    pudge.min_confirmations, ckb_wallet,
                ),
            }
        } else {
            println!(
                "faucet sender DISABLED (--no-sender): intake-only mode ({}, real_assets={})",
                mode.as_str(),
                if real_cwbtc { "ckb,cwbtc" } else { "ckb" }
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
            println!(
                "faucet mock sender enabled (max {}/batch, poll {:?}, confirm after {:?}, \
                 seed {seed:?}, ckb inputs {ckb_inputs}, cwbtc inputs {cwbtc_inputs})",
                cfg.max_recipients, cfg.poll_interval, cfg.confirm_after
            );
        }
    } else {
        #[cfg(not(feature = "local-mock"))]
        unreachable!("standard build always sets real_ckb = true");
        #[cfg(feature = "local-mock")]
        println!(
            "faucet sender DISABLED (--no-sender): intake-only mode ({})",
            mode.as_str()
        );
    }
    let app = router_with_proxy_hops(state, resolved.trusted_proxy_hops);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("faucet intake listening on http://{addr} (db: {db})");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

