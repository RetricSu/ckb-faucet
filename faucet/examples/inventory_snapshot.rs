//! Read-only operator CLI for dual-asset hot-wallet inventory reconciliation
//! (docs/architecture.md §5; runbook in docs/inventory-and-manual-replenishment.md).
//!
//! This is a LOCAL OPERATOR / DRILL TOOL ONLY:
//!   * Opens the faucet SQLite database strictly read-only (no migrations,
//!     no sender-mode claim, no writes).
//!   * Defaults to loopback RPC/indexer URLs; refuses non-loopback endpoints
//!     unless `--allow-non-loopback` is explicitly passed (never use against
//!     a live chain without separate authorization).
//!   * Never sends a transaction, never replenishes, and never prints key
//!     material — only the hot-wallet address and script hash.
//!
//! Usage:
//!   cargo run --offline --locked --example inventory_snapshot -- \
//!     --db /tmp/faucet-dual.db --asset all \
//!     --secrets /tmp/keys/ckb-hot.json --cwbtc-secrets /tmp/keys/cwbtc-hot.json \
//!     --rpc http://127.0.0.1:18114 --indexer http://127.0.0.1:18114 [--json]

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use faucet::inventory::{
    connect_read_only, cwbtc_plain_change_and_fee_allowance, cwbtc_recipient_capacity,
    cwbtc_token_change_min, format_cwbtc, snapshot_wallet, InventoryQuery, InventoryReport,
};
use faucet::pudge::{load_secrets, CKB_SHANNONS};
use faucet::Asset;
use serde_json::json;

fn usage() -> &'static str {
    "Usage: inventory_snapshot --db PATH --secrets CKB_JSON [--cwbtc-secrets CWBTC_JSON]\n\
     \x20          [--asset ckb|cwbtc|all] [--rpc URL] [--indexer URL]\n\
     \x20          [--min-confirmations N] [--sender-max-recipients N] [--max-fee-ckb X] [--cwbtc-max-fee-ckb X]\n\
     \x20          [--json] [--allow-non-loopback]"
}

fn parse_ckb(s: &str) -> Result<u64, String> {
    let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
    if frac.len() > 8
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("invalid CKB decimal {s:?}"));
    }
    let w: u64 = whole
        .parse()
        .map_err(|_| format!("CKB amount out of range: {s:?}"))?;
    let mut f: u64 = if frac.is_empty() {
        0
    } else {
        frac.parse()
            .map_err(|_| format!("invalid CKB decimal {s:?}"))?
    };
    for _ in frac.len()..8 {
        f *= 10;
    }
    w.checked_mul(CKB_SHANNONS)
        .and_then(|v| v.checked_add(f))
        .ok_or_else(|| format!("CKB amount out of range: {s:?}"))
}

fn is_loopback_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or("");
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

fn print_human(r: &InventoryReport) {
    println!("=== {} hot wallet ===", r.asset);
    println!(
        "  address / lock_hash : {} / {}",
        r.wallet_address, r.lock_script_hash
    );
    println!(
        "  read_at_unix / mode : {} / {:?}",
        r.read_at_unix, r.sender_mode
    );
    println!(
        "  chain / indexer_tip : {} / #{} ({})",
        r.chain, r.indexer_tip_block, r.indexer_tip_hash
    );
    println!(
        "  queued claims       : {} total, {} in next batch (max {}), {} ({} base units)",
        r.queued_claims,
        r.batch_candidate_claims,
        r.max_recipients,
        r.queued_amount_display,
        r.queued_amount_base
    );
    println!(
        "  available inputs    : {} cells (plain_ckb={}, token={}), capacity={} shannons ({} CKB), token={} base ({} cWBTC)",
        r.available_cells.len(),
        r.available_plain_ckb_cells,
        r.available_token_cells,
        r.available_capacity_shannons,
        r.available_capacity_ckb,
        r.available_token_base,
        r.available_token_cwbtc
    );
    for c in &r.available_cells {
        println!(
            "    - {} : {} shannons ({} CKB){}",
            c.outpoint,
            c.capacity_shannons,
            c.capacity_ckb,
            c.token_cwbtc
                .as_ref()
                .map(|t| format!(", {t} cWBTC"))
                .unwrap_or_default()
        );
    }
    println!(
        "  in-flight occupied  : {} cells in {} batch(es), indexer-visible capacity={} shannons ({} unknown-cap cells, tx outputs={} shannons), token={} base ({} cWBTC)",
        r.in_flight_cells,
        r.in_flight_batches.len(),
        r.in_flight_capacity_shannons,
        r.in_flight_capacity_unknown_cells,
        r.in_flight_output_capacity_shannons,
        r.in_flight_token_base,
        format_cwbtc(r.in_flight_token_base)
    );
    for b in &r.in_flight_batches {
        println!(
            "    - batch #{} {} (db={}, node={}, claims={}) inputs={}",
            b.batch_id,
            b.tx_hash,
            b.db_status,
            b.node_status,
            b.claim_count,
            b.occupied_inputs
                .iter()
                .map(|i| i.outpoint.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!(
        "  rejected occupied   : {} cells in {} batch(es), capacity={} shannons, token={} base",
        r.rejected_occupied_cells,
        r.rejected_batch_count,
        r.rejected_occupied_capacity_shannons,
        r.rejected_occupied_token_base
    );
    println!(
        "  excluded            : lagged_spent={}, unconfirmed={}, skipped={}",
        r.lagged_spent_cells, r.unconfirmed_cells, r.skipped_cells
    );
    println!(
        "  max fundable queued : {} claim(s)",
        r.max_fundable_queued_claims
    );
    println!("  stop reasons        : {}", r.stop_reasons.join(", "));
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut db: Option<String> = None;
    let mut ckb_key: Option<PathBuf> = None;
    let mut cwbtc_key: Option<PathBuf> = None;
    let mut asset = "all".to_string();
    let mut rpc = "http://127.0.0.1:18114".to_string();
    let mut indexer: Option<String> = None;
    let mut min_confirmations = 4u64;
    let mut max_recipients = 100usize;
    let mut max_fee_shannons = CKB_SHANNONS / 100;
    let mut cwbtc_max_fee_shannons = CKB_SHANNONS / 100;
    let mut as_json = false;
    let mut allow_non_loopback = false;

    while let Some(a) = args.next() {
        match a.as_str() {
            "--db" => db = Some(args.next().ok_or("--db needs a value")?),
            "--secrets" => {
                ckb_key = Some(PathBuf::from(args.next().ok_or("--secrets needs a value")?))
            }
            "--cwbtc-secrets" => {
                cwbtc_key = Some(PathBuf::from(
                    args.next().ok_or("--cwbtc-secrets needs a value")?,
                ))
            }
            "--asset" => asset = args.next().ok_or("--asset needs a value")?,
            "--rpc" => rpc = args.next().ok_or("--rpc needs a value")?,
            "--indexer" => indexer = Some(args.next().ok_or("--indexer needs a value")?),
            "--min-confirmations" => {
                min_confirmations = args
                    .next()
                    .ok_or("--min-confirmations needs a value")?
                    .parse::<u64>()?
                    .max(1);
            }
            "--sender-max-recipients" => {
                max_recipients = args
                    .next()
                    .ok_or("--sender-max-recipients needs a value")?
                    .parse::<usize>()?
                    .max(1);
            }
            "--max-fee-ckb" => {
                max_fee_shannons = parse_ckb(&args.next().ok_or("--max-fee-ckb needs a value")?)?
            }
            "--cwbtc-max-fee-ckb" => {
                cwbtc_max_fee_shannons =
                    parse_ckb(&args.next().ok_or("--cwbtc-max-fee-ckb needs a value")?)?
            }
            "--json" => as_json = true,
            "--allow-non-loopback" => allow_non_loopback = true,
            "--help" | "-h" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}\n{}", usage()).into()),
        }
    }

    let db = db.ok_or("--db is required")?;
    let ckb_key = ckb_key.ok_or("--secrets (CKB hot wallet 0600 key file) is required")?;
    let indexer = indexer.unwrap_or_else(|| rpc.clone());
    if !allow_non_loopback && (!is_loopback_url(&rpc) || !is_loopback_url(&indexer)) {
        return Err("refusing non-loopback RPC/indexer (pass --allow-non-loopback only with explicit authorization)".into());
    }

    let ckb_secrets = load_secrets(&ckb_key)?;
    let ckb_lock = ckb_secrets.lock_script().clone();
    let ckb_address = ckb_secrets.address.clone();
    let cwbtc_secrets = match &cwbtc_key {
        Some(p) => {
            let s = load_secrets(p)?;
            if s.lock_script() == &ckb_lock {
                return Err("cWBTC hot wallet must differ from the native CKB hot wallet".into());
            }
            Some(s)
        }
        None => None,
    };
    if asset != "ckb" && asset != "cwbtc" && asset != "all" {
        return Err(format!("invalid --asset {asset:?}\n{}", usage()).into());
    }
    if (asset == "cwbtc" || asset == "all") && cwbtc_secrets.is_none() {
        return Err("--cwbtc-secrets is required for --asset cwbtc|all".into());
    }

    let pool = connect_read_only(&db).await?;
    let read_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut reports = Vec::new();

    if asset == "ckb" || asset == "all" {
        let report = snapshot_wallet(
            &pool,
            InventoryQuery {
                rpc: rpc.clone(),
                indexer: indexer.clone(),
                asset: Asset::Ckb,
                lock: ckb_lock.clone(),
                wallet_address: ckb_address.clone(),
                min_confirmations,
                max_fee_shannons,
                max_recipients,
                read_at_unix: read_at,
            },
        )
        .await?;
        if !as_json {
            print_human(&report);
        }
        reports.push(report);
    }
    if asset == "cwbtc" || asset == "all" {
        let cw = cwbtc_secrets.expect("checked above");
        let address = cw.address.clone();
        let report = snapshot_wallet(
            &pool,
            InventoryQuery {
                rpc: rpc.clone(),
                indexer: indexer.clone(),
                asset: Asset::Cwbtc,
                lock: cw.lock_script().clone(),
                wallet_address: address,
                min_confirmations,
                max_fee_shannons: cwbtc_max_fee_shannons,
                max_recipients,
                read_at_unix: read_at,
            },
        )
        .await?;
        if !as_json {
            println!(
                "  cWBTC batch capacity rule: {} shannons/recipient + {} token-change min + {} plain-change/fee allowance",
                cwbtc_recipient_capacity(),
                cwbtc_token_change_min(),
                cwbtc_plain_change_and_fee_allowance()
            );
            print_human(&report);
        }
        reports.push(report);
    }

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "read_only": true,
                "loopback_only": !allow_non_loopback,
                "reports": reports,
            }))?
        );
    }
    pool.close().await;
    Ok(())
}
