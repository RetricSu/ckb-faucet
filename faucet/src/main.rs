//! Local faucet server: intake API + sender (local mock by default, or the
//! explicit real Pudge CKB mode).
//!
//! Usage (local mock, default):
//!   faucet [--db PATH] [--addr HOST:PORT]
//!          [--no-sender] [--sender-max-recipients N] [--sender-poll-ms N]
//!          [--sender-confirm-ms N] [--mock-seed S]
//!          [--mock-ckb-inputs N] [--mock-cwbtc-inputs N]
//! Defaults: --db faucet.db --addr 127.0.0.1:3000, sender ENABLED with a
//! deterministic mock RPC (no real node/wallet/funds). Pass `--no-sender`
//! to keep intake-only mode (queued claims are never batched or "sent").
//!
//! Real Pudge CKB mode (explicit opt-in, CKB claims only):
//!   faucet --real-ckb --db PATH (dedicated, non-mock database)
//!          --pudge-secrets PATH        (JSON key file, chmod 600, gitignored)
//!          [--pudge-rpc URL]           (default https://testnet.ckb.dev)
//!          [--pudge-indexer URL]       (default https://testnet.ckb.dev/indexer)
//!          [--pudge-max-fee-ckb X]     (default 0.01)
//!          [--pudge-confirmations N]   (default 4)
//!
//! Adding real Pudge cWBTC (requires --real-ckb and a SEPARATE cWBTC wallet):
//!   faucet --real-ckb --real-cwbtc --db PATH \
//!          --pudge-secrets CKB_JSON --pudge-cwbtc-secrets CWBTC_JSON
//! Real mode gates the RPC to Pudge by chain name AND genesis hash before
//! construction and again before every broadcast, sends only confirmed live
//! cells of the configured hot wallet(s), and never touches an asset that
//! is not enabled (intake rejects disabled assets with 503).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use faucet::pudge::{PudgeConfig, PudgeNode};
use faucet::pudge_cwbtc::PudgeRealEngine;
use faucet::routes::router;
use faucet::sender::{LocalNode, Sender, SenderConfig};
use faucet::{
    claim_sender_mode, FaucetState, QuotaConfig, ServiceMode, SENDER_MODE_MOCK,
    SENDER_MODE_PUDGE_REAL,
};
use faucet::mock_engine::{seed_mock_inputs, MockEngine};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = "faucet.db".to_string();
    let mut db_set = false;
    let mut addr = "127.0.0.1:3000".to_string();
    let mut sender_on = true;
    let mut poll_set = false;
    let mut cfg = SenderConfig::default();
    let mut seed = "faucet-local-demo".to_string();
    let mut ckb_inputs = 8u32;
    let mut cwbtc_inputs = 8u32;
    // Real Pudge CKB mode configuration.
    let mut real_ckb = false;
    let mut pudge_secrets_set = false;
    let mut pudge = PudgeConfig::default();
    // Optional real Pudge cWBTC extension (separate key file + wallet).
    let mut real_cwbtc = false;
    let mut pudge_cwbtc_secrets: Option<PathBuf> = None;
    let mut pudge_cwbtc_max_fee = 0u64;
    let mut pudge_cwbtc_max_fee_set = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--db" => {
                db = args.next().ok_or("--db needs a value")?;
                db_set = true;
            }
            "--addr" => addr = args.next().ok_or("--addr needs a value")?,
            "--no-sender" => sender_on = false,
            "--sender-max-recipients" => {
                cfg.max_recipients = args.next().ok_or("needs a value")?.parse()?
            }
            "--sender-poll-ms" => {
                cfg.poll_interval = Duration::from_millis(args.next().ok_or("needs a value")?.parse()?);
                poll_set = true;
            }
            "--sender-confirm-ms" => {
                cfg.confirm_after = Duration::from_millis(args.next().ok_or("needs a value")?.parse()?)
            }
            "--mock-seed" => seed = args.next().ok_or("--mock-seed needs a value")?,
            "--mock-ckb-inputs" => {
                ckb_inputs = args.next().ok_or("needs a value")?.parse()?
            }
            "--mock-cwbtc-inputs" => {
                cwbtc_inputs = args.next().ok_or("needs a value")?.parse()?
            }
            "--real-ckb" => real_ckb = true,
            "--real-cwbtc" => real_cwbtc = true,
            "--pudge-cwbtc-secrets" => {
                pudge_cwbtc_secrets = Some(PathBuf::from(
                    args.next().ok_or("--pudge-cwbtc-secrets needs a value")?,
                ));
            }
            "--pudge-cwbtc-max-fee-ckb" => {
                let text = args.next().ok_or("--pudge-cwbtc-max-fee-ckb needs a value")?;
                pudge_cwbtc_max_fee = parse_ckb(&text)?;
                pudge_cwbtc_max_fee_set = true;
            }
            "--pudge-rpc" => pudge.rpc = args.next().ok_or("--pudge-rpc needs a value")?,
            "--pudge-indexer" => pudge.indexer = args.next().ok_or("--pudge-indexer needs a value")?,
            "--pudge-secrets" => {
                pudge.secrets_path = PathBuf::from(args.next().ok_or("--pudge-secrets needs a value")?);
                pudge_secrets_set = true;
            }
            "--pudge-max-fee-ckb" => {
                let text = args.next().ok_or("--pudge-max-fee-ckb needs a value")?;
                pudge.max_fee_shannons = parse_ckb(&text)?;
            }
            "--pudge-confirmations" => {
                // 0 would allow spending a tip-block cell; require at least 1.
                pudge.min_confirmations = args.next().ok_or("needs a value")?.parse::<u64>()?.max(1);
            }
            "--help" | "-h" => {
                println!(
                    "Usage: faucet [--db PATH] [--addr HOST:PORT] [--no-sender] \
                     [--sender-max-recipients N] [--sender-poll-ms N] [--sender-confirm-ms N] \
                     [--mock-seed S] [--mock-ckb-inputs N] [--mock-cwbtc-inputs N]\n\
                     Real Pudge CKB mode: --real-ckb --db PATH --pudge-secrets PATH \
                     [--pudge-rpc URL] [--pudge-indexer URL] [--pudge-max-fee-ckb X] \
                     [--pudge-confirmations N]\n\
                     Real Pudge CKB + cWBTC mode: --real-ckb --real-cwbtc --db PATH \
                     --pudge-secrets PATH --pudge-cwbtc-secrets PATH \
                     [--pudge-cwbtc-max-fee-ckb X]"
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}").into()),
        }
    }

    if real_ckb {
        if !db_set {
            return Err(
                "real Pudge CKB mode requires an explicit dedicated --db PATH (refusing the default faucet.db)".into(),
            );
        }
        if !pudge_secrets_set {
            return Err("real Pudge CKB mode requires an explicit --pudge-secrets PATH (0600, gitignored)".into());
        }
    }

    if real_cwbtc && !real_ckb {
        return Err("--real-cwbtc requires --real-ckb (real Pudge mode)".into());
    }
    if pudge_cwbtc_secrets.is_some() && !real_cwbtc {
        return Err("--pudge-cwbtc-secrets requires --real-cwbtc".into());
    }
    if pudge_cwbtc_max_fee_set && !real_cwbtc {
        return Err("--pudge-cwbtc-max-fee-ckb requires --real-cwbtc".into());
    }
    if real_cwbtc && pudge_cwbtc_secrets.is_none() {
        return Err("real Pudge cWBTC mode requires an explicit --pudge-cwbtc-secrets PATH (0600, gitignored)".into());
    }
    let mut cwbtc_pudge = pudge.clone();
    if let Some(path) = &pudge_cwbtc_secrets {
        cwbtc_pudge.secrets_path = path.clone();
    }
    if pudge_cwbtc_max_fee_set {
        cwbtc_pudge.max_fee_shannons = pudge_cwbtc_max_fee;
    }

    let mode = if real_ckb {
        ServiceMode::PudgeReal
    } else {
        ServiceMode::Mock
    };
    // Real mode talks to a remote node: default to a 10 s poll unless the
    // operator set --sender-poll-ms (review finding F2: the mock 500 ms
    // default would rescan the whole wallet every tick).
    if real_ckb && !poll_set {
        cfg.poll_interval = Duration::from_secs(10);
    }
    let mut state = FaucetState::new_with_mode(&db, QuotaConfig::default(), mode).await?;
    if real_ckb {
        // Connect + gate the node and load key file(s) up front so wallet
        // separation (cWBTC wallet != CKB wallet) and 0600 permissions are
        // enforced even in intake-only (--no-sender) real mode.
        let engine = PudgeRealEngine::connect(
            &pudge,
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
        claim_sender_mode(&state.pool, SENDER_MODE_MOCK).await?;
        seed_mock_inputs(&state, &seed, ckb_inputs, cwbtc_inputs).await?;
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
    } else {
        println!(
            "faucet sender DISABLED (--no-sender): intake-only mode ({})",
            mode.as_str()
        );
    }
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("faucet intake listening on http://{addr} (db: {db})");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// Parse a decimal CKB amount (up to 8 fractional digits) into shannons.
fn parse_ckb(s: &str) -> Result<u64, Box<dyn std::error::Error>> {
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    if frac_part.len() > 8 || !frac_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid CKB amount {s:?}").into());
    }
    let shannons: u64 = int_part.parse::<u64>()? * 100_000_000;
    let frac: u64 = if frac_part.is_empty() {
        0
    } else {
        frac_part.parse::<u64>()? * 10u64.pow(8 - frac_part.len() as u32)
    };
    Ok(shannons + frac)
}
