//! Pudge cWBTC multi-recipient transfer verification tool.
//!
//! Fixed token parameters (docs/architecture.md section 5, cross-checked against
//! cwbtc-faucet src/config.ts @ 11ea764 and https://faucet-cwbtc.ckb.dev/guide.html):
//!   type script code_hash 0x25c29dc317811a6f6f3985a7a9ebc4838bd388d19d0feeecf0bcd60f6c0975bb
//!   hash_type type, args 0x9a1086531ed6dc69e0bd44cef5278e03faf3015b31aff60b08fb87663ce8507100000000
//!   cell dep (code) tx 0xbf6fb538763efec2a70a6a3dcb7242787087e1030c4e7d86585bc63a9d337f5f index 0

use anyhow::{anyhow, bail, Context, Result};
use ckb_jsonrpc_types::{Status, TransactionView as JsonTxView};
use ckb_sdk::{
    rpc::{ckb_indexer::{Order, SearchKey}, CkbRpcClient},
    transaction::{
        builder::{sudt::SudtTransactionBuilder, CkbTransactionBuilder},
        handler::{sudt::SudtHandler, HandlerContexts},
        input::InputIterator,
        signer::{SignContexts, TransactionSigner},
        TransactionBuilderConfiguration,
    },
    Address, AddressPayload, NetworkInfo, NetworkType, ScriptId,
};
use ckb_types::{
    bytes::Bytes,
    core::DepType,
    packed::{CellDep, OutPoint, Script},
    prelude::*,
    H256,
};
use secp256k1::{PublicKey, SecretKey};
use std::{fs, path::PathBuf, str::FromStr, thread::sleep, time::Duration};

const CWBTC_CODE_HASH: &str = "0x25c29dc317811a6f6f3985a7a9ebc4838bd388d19d0feeecf0bcd60f6c0975bb";
const CWBTC_ARGS: &str = "0x9a1086531ed6dc69e0bd44cef5278e03faf3015b31aff60b08fb87663ce8507100000000";
const CWBTC_DEP_TX: &str = "0xbf6fb538763efec2a70a6a3dcb7242787087e1030c4e7d86585bc63a9d337f5f";
const CWBTC_DEP_INDEX: u32 = 0;

fn dep_index_to_json(idx: ckb_types::packed::Uint32) -> ckb_jsonrpc_types::Uint32 {
    let v: u32 = idx.unpack();
    v.into()
}

fn cwbtc_code_hash() -> H256 {
    H256::from_str(&CWBTC_CODE_HASH[2..]).unwrap()
}
fn cwbtc_dep_tx_hash() -> H256 {
    H256::from_str(&CWBTC_DEP_TX[2..]).unwrap()
}
fn cwbtc_type_script() -> Script {
    Script::new_builder()
        .code_hash(cwbtc_code_hash().pack())
        .hash_type(ckb_types::core::ScriptHashType::Type)
        .args(Bytes::from(hex::decode(&CWBTC_ARGS[2..]).unwrap()).pack())
        .build()
}

fn cwbtc_cell_dep() -> CellDep {
    CellDep::new_builder()
        .out_point(
            OutPoint::new_builder()
                .tx_hash(cwbtc_dep_tx_hash().pack())
                .index(CWBTC_DEP_INDEX)
                .build(),
        )
        .dep_type(DepType::Code)
        .build()
}

fn key_path() -> PathBuf {
    PathBuf::from(env("PUDGE_KEY_FILE", "secrets/pudge_key.txt"))
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn rpc_url() -> String {
    env("CKB_RPC_URL", "https://testnet.ckb.dev")
}

fn load_key(create: bool) -> Result<SecretKey> {
    let path = key_path();
    if path.exists() {
        let raw = fs::read_to_string(&path)?.trim().to_string();
        let raw = raw.strip_prefix("0x").unwrap_or(&raw);
        let bytes = hex::decode(raw).context("key file is not 32-byte hex")?;
        return SecretKey::from_slice(&bytes).context("invalid secp256k1 key");
    }
    if !create {
        bail!("key file not found: {}", path.display());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let sk = SecretKey::new(&mut secp256k1::rand::thread_rng());
    fs::write(&path, format!("0x{}", hex::encode(&sk.secret_bytes())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(sk)
}

fn wallet_address(sk: &SecretKey) -> Result<Address> {
    let pubkey = PublicKey::from_secret_key(&ckb_sdk::SECP256K1.clone(), sk);
    Ok(Address::new(
        NetworkType::Testnet,
        AddressPayload::from_pubkey(&pubkey),
        true,
    ))
}

fn lock_script(addr: &Address) -> Script {
    addr.payload().into()
}

fn cmd_hashcheck() -> Result<()> {
    // SDK ground truth: script hashes via ckb-types molecule + ckb-default-hash.
    let client = CkbRpcClient::new(&rpc_url());
    let op = cwbtc_cell_dep().out_point();
    let cell = client
        .get_live_cell(
            ckb_jsonrpc_types::OutPoint {
                tx_hash: op.tx_hash().unpack(),
                index: dep_index_to_json(op.index()),
            },
            true,
        )
        .context("get_live_cell failed")?
        .cell
        .context("dep cell missing")?;
    let data = cell.data.context("dep cell data missing")?.content;
    let data_hash = ckb_types::packed::CellOutput::calc_data_hash(data.as_bytes());
    println!("dep cell data hash:   {data_hash}");
    if let Some(t) = &cell.output.type_ {
        let script: Script = t.clone().into();
        println!("dep cell type script: {script}");
        println!("dep cell type hash:   {}", script.calc_script_hash());
    }
    let ts = cwbtc_type_script();
    println!("cWBTC type script:    {ts}");
    println!("cWBTC type hash:      {}", ts.calc_script_hash());
    println!("expected code_hash:   {CWBTC_CODE_HASH}");
    Ok(())
}

fn cmd_keygen() -> Result<()> {
    let pre_existing = key_path().exists();
    let sk = load_key(true)?;
    let _ = &sk;
    let addr = wallet_address(&sk)?;
    let lock = lock_script(&addr);
    println!(
        "key file:      {} ({})",
        key_path().display(),
        if pre_existing { "existing" } else { "created" }
    );
    println!("private key:   <redacted, stored locally only>");
    println!("address:       {}", addr);
    println!("lock.code_hash {}", lock.code_hash());
    println!("lock.hash_type {}", lock.hash_type());
    println!("lock.args      0x{}", hex::encode(&lock.args().raw_data()));
    Ok(())
}

fn cmd_info() -> Result<()> {
    let client = CkbRpcClient::new(&rpc_url());
    let info = client
        .get_blockchain_info()
        .map_err(|e| anyhow!("RPC get_blockchain_info failed: {e}"))?;
    println!("rpc url:     {}", rpc_url());
    println!("chain:       {}", info.chain);
    if info.chain != "ckb_testnet" {
        bail!("connected chain is not Pudge testnet (ckb_testnet)");
    }
    let op = cwbtc_cell_dep().out_point();
    let cell = client
        .get_live_cell(
            ckb_jsonrpc_types::OutPoint {
                tx_hash: op.tx_hash().unpack(),
                index: dep_index_to_json(op.index()),
            },
            true,
        )
        .context("get_live_cell for cWBTC dep failed")?;
    match cell.status.as_str() {
        "live" => {
            let c = cell.cell.context("live cell body missing")?;
            println!("cWBTC dep cell is LIVE: {}#{}", op.tx_hash(), op.index());
            if let Some(t) = c.output.type_ {
                println!("  dep cell type.code_hash {}", t.code_hash);
                println!("  dep cell type.hash_type {}", t.hash_type);
                println!("  dep cell type.args       0x{}", hex::encode(t.args.as_bytes()));
            } else {
                println!("  dep cell has no type script (code cell)");
            }
        }
        other => println!("cWBTC dep cell status: {other:?}"),
    }
    println!("expected type code_hash    {CWBTC_CODE_HASH}");
    let ts = cwbtc_type_script();
    println!("cWBTC type script (fixed):");
    println!("  code_hash {}", ts.code_hash());
    println!("  hash_type {}", ts.hash_type());
    println!("  args      0x{}", hex::encode(&ts.args().raw_data()));
    println!("cell dep (fixed): tx {CWBTC_DEP_TX} index {CWBTC_DEP_INDEX} (dep_type code)");
    Ok(())
}

fn cmd_balance() -> Result<()> {
    let sk = load_key(false)?;
    let addr = wallet_address(&sk)?;
    let lock = lock_script(&addr);
    println!("address: {}", addr);
    println!(
        "lock:    {} {} 0x{}",
        lock.code_hash(),
        lock.hash_type(),
        hex::encode(&lock.args().raw_data())
    );
    let client = CkbRpcClient::new(&rpc_url());
    let ts = cwbtc_type_script();
    let search_key = SearchKey {
        script: lock.into(),
        script_type: ckb_sdk::rpc::ckb_indexer::ScriptType::Lock,
        script_search_mode: Some(ckb_sdk::rpc::ckb_indexer::SearchMode::Exact),
        filter: None,
        with_data: Some(true),
        group_by_transaction: None,
    };
    let mut cursor = None;
    let mut plain_total: u64 = 0;
    let mut token_total: u128 = 0;
    let mut plain_cells = 0usize;
    let mut token_cells = 0usize;
    loop {
        let resp = client
            .get_cells(
                search_key.clone(),
                Order::Asc,
                500u32.into(),
                cursor,
            )
            .context("indexer get_cells failed")?;
        for cell in &resp.objects {
            let capacity: u64 = cell.output.capacity.into();
            let data: &[u8] = cell
                .output_data
                .as_ref()
                .map(|d| d.as_bytes())
                .unwrap_or(&[]);
            let is_cwbtc = cell
                .output
                .type_
                .as_ref()
                .map(|t| {
                    let s: Script = t.clone().into();
                    s == ts
                })
                == Some(true);
            if is_cwbtc {
                token_cells += 1;
                let amount = if data.len() >= 16 {
                    u128::from_le_bytes(data[0..16].try_into().unwrap())
                } else {
                    0
                };
                token_total += amount;
                println!(
                    "cWBTC cell {}#{} capacity={} amount_raw={} ({})",
                    cell.out_point.tx_hash,
                    u32::from(cell.out_point.index),
                    capacity,
                    amount,
                    decimal8(amount)
                );
            } else {
                plain_cells += 1;
                plain_total += capacity;
                println!(
                    "CKB  cell {}#{} capacity={} data_len={}",
                    cell.out_point.tx_hash,
                    u32::from(cell.out_point.index),
                    capacity,
                    data.len()
                );
            }
        }
        if resp.last_cursor.as_bytes().is_empty() {
            break;
        }
        cursor = Some(resp.last_cursor);
    }
    println!("---");
    println!(
        "plain CKB cells: {plain_cells} total capacity {} CKB",
        decimal8(plain_total as u128)
    );
    println!(
        "cWBTC cells:     {token_cells} total raw {token_total} ({})",
        decimal8(token_total)
    );
    Ok(())
}

fn decimal8(raw: u128) -> String {
    format!("{}.{:08}", raw / 100_000_000, raw % 100_000_000)
}

fn parse_amount(s: &str) -> Result<u128> {
    if let Some(dot) = s.find('.') {
        let (i, f) = (&s[..dot], &s[dot + 1..]);
        if f.len() > 8 {
            bail!("too many decimals in {s}");
        }
        let mut frac = f.to_string();
        while frac.len() < 8 {
            frac.push('0');
        }
        let a: u128 = i.parse().context("amount integer part")?;
        let b: u128 = frac.parse().context("amount fraction part")?;
        Ok(a * 100_000_000 + b)
    } else {
        Ok(s.parse::<u128>()? * 100_000_000)
    }
}

fn cmd_send(recipients: &[String], capacity_shannon: u64, send: bool) -> Result<()> {
    if recipients.len() < 4 || recipients.len() % 2 != 0 {
        bail!(
            "usage: send [--no-send] [--ckb-cap N] <addr1> <amount1> <addr2> <amount2> [...]  (amount in cWBTC, max 8 decimals)"
        );
    }
    let sk = load_key(false)?;
    let sender_addr = wallet_address(&sk)?;
    let network_info = NetworkInfo::new(NetworkType::Testnet, rpc_url());

    let mut configuration =
        TransactionBuilderConfiguration::new_with_network(network_info.clone())?;
    // Register cWBTC: full type script via set_sudt_type_script + custom sudt handler
    // carrying the existing Pudge cWBTC cell dep.
    configuration
        .script_handlers
        .push(Box::new(SudtHandler::new_with_customize(
            vec![cwbtc_cell_dep()],
            ScriptId::new_type(cwbtc_code_hash()),
        )));

    let iterator =
        InputIterator::new_with_address(std::slice::from_ref(&sender_addr), &network_info);

    let mut builder = SudtTransactionBuilder::new(
        configuration,
        iterator,
        lock_script(&sender_addr), // only used to derive default type script; overridden below
        false,
    )?;
    builder.set_sudt_type_script(cwbtc_type_script());

    for pair in recipients.chunks(2) {
        let to = Address::from_str(&pair[0]).map_err(|e| anyhow!("recipient address: {e}"))?;
        let amount = parse_amount(&pair[1])?;
        let lock: Script = to.payload().into();
        // mirror existing faucet config: fixed 200 CKB per recipient output
        let data = amount.to_le_bytes().to_vec();
        let dummy = ckb_types::packed::CellOutput::new_builder()
            .lock(lock)
            .type_(Some(cwbtc_type_script()).pack())
            .build();
        let required = dummy
            .occupied_capacity(ckb_types::core::Capacity::bytes(data.len()).unwrap())
            .unwrap()
            .as_u64();
        let cap = capacity_shannon.max(required);
        let output = dummy.as_builder().capacity(cap).build();
        builder.add_output_and_data(output, data.pack());
        println!(
            "recipient {} -> amount_raw={} capacity={} (min_required={})",
            pair[0], amount, cap, required
        );
    }

    let contexts = HandlerContexts::default();
    let mut tx_with_groups = builder.build(&contexts)?;

    let privkey: H256 = H256::from_slice(&sk.secret_bytes()).expect("32-byte key");
    TransactionSigner::new(&network_info).sign_transaction(
        &mut tx_with_groups,
        &SignContexts::new_sighash_h256(vec![privkey])?,
    )?;
    let signed = tx_with_groups.get_tx_view().clone();
    let tx_hash = signed.hash();
    let signed_json = JsonTxView::from(signed.clone());
    let serialized = signed.data().as_bytes().len();

    println!("--- built & signed ---");
    println!("tx hash:        {tx_hash}");
    println!("signed tx size: {serialized} bytes");
    println!("inputs: {}", signed.inputs().len());
    for (i, inp) in signed.inputs().into_iter().enumerate() {
        println!(
            "  in[{i}] {}#{}",
            inp.previous_output().tx_hash(),
            inp.previous_output().index()
        );
    }
    let ts = cwbtc_type_script();
    for (i, (out, data)) in signed
        .outputs()
        .into_iter()
        .zip(signed.outputs_data().into_iter())
        .enumerate()
    {
        let amt = if data.raw_data().len() >= 16 {
            u128::from_le_bytes(data.raw_data()[0..16].try_into().unwrap())
        } else {
            0
        };
        let t = out
            .type_()
            .to_opt()
            .map(|t| format!("type {} {}", t.code_hash(), t.hash_type()))
            .unwrap_or_else(|| "no type".into());
        println!(
            "  out[{i}] capacity={} lock.code_hash={} {} data_len={} amount_raw={}",
            { let c: u64 = out.capacity().unpack(); c },
            out.lock().code_hash(),
            t,
            data.raw_data().len(),
            amt
        );
        let is_cwbtc = out.type_().to_opt().as_ref() == Some(&ts);
        println!("         cwbtc_type_match={is_cwbtc}");
    }
    let cell_deps: Vec<_> = signed.cell_deps().into_iter().collect();
    println!("cell deps: {}", cell_deps.len());
    for dep in &cell_deps {
        println!(
            "  dep {}#{} ({:?})",
            dep.out_point().tx_hash(),
            dep.out_point().index(),
            dep.dep_type()
        );
    }

    fs::create_dir_all("evidence")?;
    let ev_path = format!("evidence/tx_{tx_hash}.json");
    fs::write(&ev_path, serde_json::to_string_pretty(&signed_json)?)?;
    println!("signed tx saved to {ev_path}");

    if !send {
        println!("--no-send: transaction NOT broadcast");
        return Ok(());
    }

    let client = CkbRpcClient::new(&rpc_url());
    match client.estimate_cycles(signed_json.inner.clone()) {
        Ok(c) => println!("estimate_cycles: {} ({})", c.cycles, c.cycles.value()),
        Err(e) => println!("estimate_cycles failed: {e}"),
    }
    let sent = client
        .send_transaction(signed_json.inner, None)
        .map_err(|e| anyhow!("send_transaction failed: {e}"))?;
    println!("broadcast accepted, hash: {sent}");
    Ok(())
}

fn resolve_input(
    client: &mut CkbRpcClient,
    op: &ckb_jsonrpc_types::OutPoint,
) -> Result<(u64, bool, u128)> {
    let ts = cwbtc_type_script();
    let live = client
        .get_live_cell(op.clone(), true)
        .with_context(|| format!("get_live_cell {}#{} failed", op.tx_hash, u32::from(op.index)))?;
    if live.status == "live" {
        let c = live.cell.context("live cell missing")?;
        let cap: u64 = c.output.capacity.into();
        let data = c.data.map(|d| d.content.into_bytes()).unwrap_or_default();
        let is_cwbtc = c
            .output
            .type_
            .as_ref()
            .map(|t| {
                let s: Script = t.clone().into();
                s == ts
            })
            .unwrap_or(false);
        let amt = if is_cwbtc && data.len() >= 16 {
            u128::from_le_bytes(data[0..16].try_into().unwrap())
        } else {
            0
        };
        return Ok((cap, is_cwbtc, amt));
    }
    // input already consumed: read it from the creating transaction
    let prev = client
        .get_transaction(op.tx_hash.clone())
        .with_context(|| format!("get_transaction {} failed", op.tx_hash))?
        .ok_or_else(|| anyhow!("creating tx {} not found", op.tx_hash))?;
    let json_view = match prev
        .transaction
        .context("creating tx body missing")?
        .inner
    {
        ckb_jsonrpc_types::Either::Left(v) => v,
        _ => bail!("unexpected hex response format"),
    };
    let out = json_view
        .inner
        .outputs
        .get(u32::from(op.index) as usize)
        .ok_or_else(|| anyhow!("output index out of range"))?;
    let data: &[u8] = json_view
        .inner
        .outputs_data
        .get(u32::from(op.index) as usize)
        .map(|d| d.as_bytes())
        .unwrap_or(&[]);
    let cap: u64 = out.capacity.into();
    let is_cwbtc = out
        .type_
        .as_ref()
        .map(|t| {
            let s: Script = t.clone().into();
            s == ts
        })
        .unwrap_or(false);
    let amt = if is_cwbtc && data.len() >= 16 {
        u128::from_le_bytes(data[0..16].try_into().unwrap())
    } else {
        0
    };
    Ok((cap, is_cwbtc, amt))
}

fn cmd_inspect(tx_hash: &str, wait_confirm: bool) -> Result<()> {
    let hash = H256::from_str(tx_hash.trim_start_matches("0x")).context("tx hash parse")?;
    let mut client = CkbRpcClient::new(&rpc_url());
    let t0 = std::time::Instant::now();
    loop {
        let status = client
            .get_transaction_status(hash.clone())
            .context("get_transaction_status failed")?;
        match status.tx_status.status {
            Status::Committed => break,
            Status::Rejected => bail!("transaction rejected: {:?}", status.tx_status.reason),
            ref other => {
                println!("status: {other:?} (elapsed {:?})", t0.elapsed());
                if !wait_confirm {
                    break;
                }
                sleep(Duration::from_secs(10));
            }
        }
    }
    let resp = client
        .get_transaction(hash.clone())
        .context("get_transaction failed")?
        .ok_or_else(|| anyhow!("tx not found"))?;
    let tx_status = resp.tx_status;
    let block_hash = tx_status
        .block_hash
        .clone()
        .ok_or_else(|| anyhow!("no block hash yet"))?;
    let header = client
        .get_header(block_hash.clone())
        .context("get_header failed")?
        .ok_or_else(|| anyhow!("header not found"))?;
    let tip = client.get_tip_header().context("get_tip_header failed")?;
    let tx_number: u64 = header.inner.number.into();
    let tip_number: u64 = tip.inner.number.into();
    let confirmations = tip_number.saturating_sub(tx_number);

    let json_view = match resp.transaction.context("tx body missing")?.inner {
        ckb_jsonrpc_types::Either::Left(v) => v,
        _ => bail!("unexpected hex response format"),
    };
    let packed_tx: ckb_types::packed::Transaction = json_view.inner.clone().into();
    let serialized = packed_tx.as_bytes().len();

    let mut in_capacity: u64 = 0;
    let mut in_token: u128 = 0;
    let mut in_plain_capacity: u64 = 0;
    println!("=== inputs ===");
    let raw_tx = packed_tx.raw();
    for (i, inp) in raw_tx.inputs().into_iter().enumerate() {
        let op = inp.previous_output();
        let json_op = ckb_jsonrpc_types::OutPoint {
            tx_hash: op.tx_hash().unpack(),
            index: dep_index_to_json(op.index()),
        };
        let (cap, is_cwbtc, amt) = resolve_input(&mut client, &json_op)?;
        in_capacity += cap;
        in_token += amt;
        if !is_cwbtc {
            in_plain_capacity += cap;
        }
        println!(
            "in[{i}] {}#{} capacity={} cwbtc={} amount_raw={}",
            op.tx_hash(),
            op.index(),
            cap,
            is_cwbtc,
            amt
        );
    }
    let mut out_capacity: u64 = 0;
    let mut out_token_recipients: u128 = 0;
    let mut out_token_change: u128 = 0;
    let ts = cwbtc_type_script();
    let sender_lock = lock_script(&wallet_address(&load_key(false)?)?);
    println!("=== outputs ===");
    for (i, (out, data)) in raw_tx
        .outputs()
        .into_iter()
        .zip(raw_tx.outputs_data().into_iter())
        .enumerate()
    {
        let cap: u64 = out.capacity().unpack();
        let amt = if data.raw_data().len() >= 16 {
            u128::from_le_bytes(data.raw_data()[0..16].try_into().unwrap())
        } else {
            0
        };
        let is_cwbtc = out.type_().to_opt().as_ref() == Some(&ts);
        out_capacity += cap;
        if is_cwbtc {
            if out.lock() == sender_lock {
                out_token_change += amt;
            } else {
                out_token_recipients += amt;
            }
        }
        println!(
            "out[{i}] capacity={} lock.code_hash={} lock.args=0x{} cwbtc={} amount_raw={} is_change={}",
            cap,
            out.lock().code_hash(),
            hex::encode(&out.lock().args().raw_data()),
            is_cwbtc,
            amt,
            is_cwbtc && out.lock() == sender_lock
        );
    }
    let fee = in_capacity.saturating_sub(out_capacity);
    println!("=== summary ===");
    println!("tx hash:        {tx_hash}");
    println!("block:          {tx_number} (hash {block_hash})");
    println!("tip:            {tip_number}");
    println!("confirmations:  {confirmations}");
    println!("time in pool -> committed: {:?}", t0.elapsed());
    println!("tx size:        {serialized} bytes");
    println!("cycles(pooled): {:?}", resp.cycles.map(|c| c.value()));
    println!(
        "fee:            {fee} shannons ({}.{:08} CKB)",
        fee / 100_000_000,
        fee % 100_000_000
    );
    println!("token in:       {in_token} raw");
    println!("token out:      recipients {out_token_recipients} + change {out_token_change}");
    println!(
        "token conserve: {}",
        if in_token == out_token_recipients + out_token_change {
            "OK"
        } else {
            "MISMATCH"
        }
    );
    println!("plain CKB in:   {in_plain_capacity}");
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        bail!("usage: cwbtc-verify <keygen|info|balance|send|inspect> ...\n  env: CKB_RPC_URL, PUDGE_KEY_FILE");
    };
    match cmd.as_str() {
        "keygen" => cmd_keygen(),
        "hashcheck" => cmd_hashcheck(),
        "info" => cmd_info(),
        "balance" => cmd_balance(),
        "send" => {
            let mut send = true;
            let mut cap: u64 = 200_0000_0000; // 200 CKB per recipient output, mirrors existing faucet
            let mut rest: Vec<String> = Vec::new();
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--no-send" => send = false,
                    "--ckb-cap" => {
                        let v = it.next().ok_or_else(|| anyhow!("--ckb-cap value"))?;
                        cap = v.parse::<u64>()? * 100_000_000;
                    }
                    other => rest.push(other.to_string()),
                }
            }
            cmd_send(&rest, cap, send)
        }
        "inspect" => {
            let tx_hash = args.get(1).ok_or_else(|| anyhow!("inspect <tx_hash>"))?;
            cmd_inspect(tx_hash, true)
        }
        other => bail!("unknown command: {other}"),
    }
}

// hex helpers (avoid pulling extra deps)
mod hex {
    pub fn encode(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
    pub fn decode(s: &str) -> Result<Vec<u8>, anyhow::Error> {
        if s.len() % 2 != 0 {
            anyhow::bail!("odd hex length");
        }
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.into()))
            .collect()
    }
}
