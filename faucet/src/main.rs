//! Local faucet server: intake API + optional local mock sender.
//!
//! Usage:
//!   faucet [--db PATH] [--addr HOST:PORT]
//!          [--no-sender] [--sender-max-recipients N] [--sender-poll-ms N]
//!          [--sender-confirm-ms N] [--mock-seed S]
//!          [--mock-ckb-inputs N] [--mock-cwbtc-inputs N]
//! Defaults: --db faucet.db --addr 127.0.0.1:3000, sender ENABLED with a
//! deterministic mock RPC (no real node/wallet/funds). Pass `--no-sender`
//! to keep intake-only mode (queued claims are never batched or "sent").

use std::sync::Arc;
use std::time::Duration;

use faucet::routes::router;
use faucet::sender::{seed_mock_inputs, LocalNode, Sender, SenderConfig};
use faucet::{FaucetState, QuotaConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = "faucet.db".to_string();
    let mut addr = "127.0.0.1:3000".to_string();
    let mut sender_on = true;
    let mut cfg = SenderConfig::default();
    let mut seed = "faucet-local-demo".to_string();
    let mut ckb_inputs = 8u32;
    let mut cwbtc_inputs = 8u32;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--db" => db = args.next().ok_or("--db needs a value")?,
            "--addr" => addr = args.next().ok_or("--addr needs a value")?,
            "--no-sender" => sender_on = false,
            "--sender-max-recipients" => {
                cfg.max_recipients = args.next().ok_or("needs a value")?.parse()?
            }
            "--sender-poll-ms" => {
                cfg.poll_interval = Duration::from_millis(args.next().ok_or("needs a value")?.parse()?)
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
            "--help" | "-h" => {
                println!(
                    "Usage: faucet [--db PATH] [--addr HOST:PORT] [--no-sender] \
                     [--sender-max-recipients N] [--sender-poll-ms N] [--sender-confirm-ms N] \
                     [--mock-seed S] [--mock-ckb-inputs N] [--mock-cwbtc-inputs N]"
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}").into()),
        }
    }

    let state = FaucetState::new(&db, QuotaConfig::default()).await?;
    if sender_on {
        seed_mock_inputs(&state, &seed, ckb_inputs, cwbtc_inputs).await?;
        let node = Arc::new(LocalNode::new(cfg.confirm_after));
        let sender = Arc::new(Sender::new(state.clone(), node, cfg.clone()));
        tokio::spawn(async move { sender.run().await });
        println!(
            "faucet mock sender enabled (max {}/batch, poll {:?}, confirm after {:?}, \
             seed {seed:?}, ckb inputs {ckb_inputs}, cwbtc inputs {cwbtc_inputs})",
            cfg.max_recipients, cfg.poll_interval, cfg.confirm_after
        );
    } else {
        println!("faucet mock sender DISABLED (--no-sender): intake-only mode");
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
