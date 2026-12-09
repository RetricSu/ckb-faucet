//! Local faucet intake server.
//!
//! Usage: faucet [--db PATH] [--addr HOST:PORT]
//! Defaults: --db faucet.db --addr 127.0.0.1:3000

use faucet::routes::router;
use faucet::{FaucetState, QuotaConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = "faucet.db".to_string();
    let mut addr = "127.0.0.1:3000".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--db" => db = args.next().ok_or("--db needs a value")?,
            "--addr" => addr = args.next().ok_or("--addr needs a value")?,
            "--help" | "-h" => {
                println!("Usage: faucet [--db PATH] [--addr HOST:PORT]");
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}").into()),
        }
    }

    let state = FaucetState::new(&db, QuotaConfig::default()).await?;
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
