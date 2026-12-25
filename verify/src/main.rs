//! Pudge（CKB testnet）原生 CKB 批量发放技术验证工具。
//!
//! 本工具只使用本任务专用的 Pudge 测试钱包（私钥保存在 --secrets 指定的本地文件中，
//! 不打印、不提交）。支持：生成专用钱包、查询 live cells、拆分输入、构造并签名
//! 多收款批量交易、广播、轮询确认并落盘证据 JSON。
//!
//! 证据文件写入 --evidence-dir（默认 verify/evidence），包括每笔交易哈希、输入
//! outpoint、输出、找零、手续费、签名交易体积、cycles、提交时间与确认时间。

use std::{fs, path::PathBuf, str::FromStr};

use anyhow::{anyhow, bail, Context, Result};
use ckb_hash::new_blake2b;
use ckb_jsonrpc_types as json;
use ckb_sdk::{
    constants::SIGHASH_TYPE_HASH,
    rpc::{
        ckb_indexer::{Order, ScriptType, SearchKey},
        CkbRpcClient, IndexerRpcClient,
    },
    traits::DefaultCellDepResolver,
    Address, AddressPayload, NetworkType, ScriptId, SECP256K1,
};
use ckb_types::{
    bytes::Bytes,
    core::{BlockView, ScriptHashType, TransactionBuilder, TransactionView},
    packed::{CellDep, CellInput, CellOutput, OutPoint, Script, WitnessArgs},
    prelude::*,
    H160, H256,
};
use clap::{Parser, Subcommand};
use rand::RngCore;
use secp256k1::{Message, SecretKey};
use serde::{Deserialize, Serialize};
use serde_json::json;

const CKB: u64 = 100_000_000; // 1 CKB = 10^8 shannons
/// secp256k1_blake160 lock 输出的最低占用容量（8 + 32 + 1 + 20）
const MIN_OCCUPIED_CAPACITY: u64 = 61 * CKB;
/// 测试网常用费率：1000 shannons / KB
const FEE_RATE_PER_KB: u64 = 1000;

#[derive(Parser)]
#[command(about = "Pudge 原生 CKB 批量发放验证工具", version)]
struct Cli {
    /// CKB RPC 地址
    #[arg(long, default_value = "https://testnet.ckb.dev")]
    rpc: String,
    /// 索引器 RPC 地址
    #[arg(long, default_value = "https://testnet.ckb.dev/indexer")]
    indexer: String,
    /// 本地秘密配置文件（不提交、不打印私钥）
    #[arg(long, default_value = ".secrets/local.toml")]
    secrets: PathBuf,
    /// 证据输出目录
    #[arg(long, default_value = "verify/evidence")]
    evidence_dir: PathBuf,
    /// sighash cell dep 缓存文件（JSON）。设置后不再访问创世块 RPC，便于离线/模拟环境复跑
    #[arg(long)]
    cell_dep_file: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 生成本任务专用测试钱包（1 个付款钱包 + 4 个收款地址），私钥写入 secrets 文件
    GenKey,
    /// 打印付款钱包与收款地址（用于给 PUDGE_TEST_ADDRESS 赋值，不接触私钥）
    Address,
    /// 把 sighash cell dep 保存为 JSON 文件（供 --cell-dep-file 离线复用）
    SaveCellDep {
        /// 输出路径
        #[arg(long)]
        out: PathBuf,
    },
    /// 列出付款钱包的 live cells（仅普通 CKB cell）
    Cells,
    /// 把一个 live cell 拆成多个独立输入（全部找零回自己，余量为手续费）
    Split {
        /// 证据标签，如 split1
        #[arg(long)]
        tag: String,
        /// 输入 outpoint，格式 tx_hash:index
        #[arg(long)]
        input: String,
        /// 拆分后的每个输出容量（CKB，如 4900），至少两个；余量自动找零回钱包
        #[arg(long, value_delimiter = ',')]
        outputs: Vec<String>,
        /// 拆分交易实际手续费上限（CKB，默认 0.01），超过即拒绝构造
        #[arg(long, default_value = "0.01")]
        max_fee_ckb: String,
        /// 构造后直接广播
        #[arg(long)]
        send: bool,
    },
    /// 构造并签名一笔多收款批量交易（收款 + 找零 + 手续费）
    Batch {
        /// 证据标签，如 batch1
        #[arg(long)]
        tag: String,
        /// 输入 outpoints（逗号分隔，互不重叠由工具强制校验）
        #[arg(long, value_delimiter = ',')]
        inputs: Vec<String>,
        /// 收款人，格式 ckt1...:金额CKB（逗号分隔，至少两个）
        #[arg(long, value_delimiter = ',')]
        recipients: Vec<String>,
        /// 构造后直接广播
        #[arg(long)]
        send: bool,
    },
    /// 用证据中保存的签名交易原字节重放广播（响应不明后的受控重播）
    Resend {
        /// 证据标签
        #[arg(long)]
        tag: String,
    },
    /// 查询交易链上状态，可选等待确认并把结果写回证据文件
    Status {
        /// 证据标签
        #[arg(long)]
        tag: String,
        /// 等待确认的最长秒数（0 = 只查一次）
        #[arg(long, default_value = "0")]
        wait: u64,
        /// 确认后核对收款输出是否已在链上可查
        #[arg(long)]
        check_recipients: bool,
    },
}

// ---------- 秘密配置 ----------

#[derive(Serialize, Deserialize)]
struct Secrets {
    private_key: String,
    address: String,
    recipients: Vec<RecipientSecret>,
}

#[derive(Serialize, Deserialize)]
struct RecipientSecret {
    address: String,
    note: String,
}

fn load_secrets(path: &PathBuf) -> Result<Secrets> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("无法读取 secrets 文件 {:?}，请先运行 gen-key", path))?;
    let mut secrets: Secrets = toml::from_str(&text).context("secrets 文件解析失败")?;
    // 钱包展示地址统一由私钥锁脚本派生为 CKB2021 长地址（旧 TOML 存的短地址不原样输出），
    // 非空 address 字段仍校验与私钥锁脚本一致。收款地址同样重编码为 CKB2021 长地址。
    let wallet_lock = key_to_lock(&wallet_key(&secrets)?);
    if !secrets.address.trim().is_empty() {
        let given = Address::from_str(secrets.address.trim())
            .map_err(|e| anyhow!("secrets 中 address 非法: {e}"))?;
        if given.network() != NetworkType::Testnet || Script::from(&given) != wallet_lock {
            bail!("secrets 中 address 与 private_key 推导的钱包不一致");
        }
    }
    secrets.address = lock_to_address(&wallet_lock).to_string();
    for r in &mut secrets.recipients {
        let a = Address::from_str(r.address.trim())
            .map_err(|e| anyhow!("secrets 中收款地址非法: {e}"))?;
        if a.network() != NetworkType::Testnet {
            bail!("secrets 中收款地址不是测试网地址");
        }
        r.address = lock_to_address(&Script::from(&a)).to_string();
    }
    Ok(secrets)
}

fn save_secrets(path: &PathBuf, secrets: &Secrets) -> Result<()> {
    let text = toml::to_string_pretty(secrets)?;
    fs::write(path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

// ---------- 基础工具 ----------

fn lock_from_pubkey_hash(hash160: &H160) -> Script {
    Script::new_builder()
        .code_hash(SIGHASH_TYPE_HASH.pack())
        .hash_type(ScriptHashType::Type)
        .args(Bytes::from(hash160.as_bytes().to_vec()).pack())
        .build()
}

fn key_to_lock(key: &SecretKey) -> Script {
    let pubkey = secp256k1::PublicKey::from_secret_key(&SECP256K1, key);
    let hash160 = H160::from_slice(&ckb_hash::blake2b_256(&pubkey.serialize()[..])[..20])
        .expect("blake160");
    lock_from_pubkey_hash(&hash160)
}

fn lock_to_address(lock: &Script) -> Address {
    Address::new(
        NetworkType::Testnet,
        AddressPayload::from(lock.clone()),
        true,
    )
}

fn parse_ckb_amount(s: &str) -> Result<u64> {
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    if frac_part.len() > 8 || !frac_part.bytes().all(|b| b.is_ascii_digit()) {
        bail!("无效的 CKB 金额: {}", s);
    }
    let int_shannons: u64 = int_part.parse::<u64>().context("金额整数部分非法")? * CKB;
    let frac: u64 = if frac_part.is_empty() {
        0
    } else {
        frac_part.parse::<u64>()? * 10u64.pow(8 - frac_part.len() as u32)
    };
    Ok(int_shannons + frac)
}

fn parse_outpoint(s: &str) -> Result<OutPoint> {
    let (tx_hash, index) = s
        .split_once(':')
        .with_context(|| format!("outpoint 格式应为 tx_hash:index, 收到: {}", s))?;
    let tx_hash = H256::from_str(tx_hash).context("outpoint tx_hash 非法")?;
    let index: u32 = index.parse().context("outpoint index 非法")?;
    Ok(OutPoint::new_builder()
        .tx_hash(tx_hash.pack())
        .index(index)
        .build())
}

fn outpoint_id(op: &OutPoint) -> String {
    let idx: u32 = op.index().unpack();
    format!("{}:{}", hex::encode(op.tx_hash().as_slice()), idx)
}

fn parse_recipient(s: &str) -> Result<(Script, u64, String)> {
    let (addr, amount) = s
        .split_once(':')
        .with_context(|| format!("收款人格式应为 ckt1...:金额CKB, 收到: {}", s))?;
    let address = Address::from_str(addr)
        .map_err(|e| anyhow!("收款地址解析失败（必须是合法 Pudge ckt1 地址）: {}", e))?;
    if address.network() != NetworkType::Testnet {
        bail!("收款地址不是测试网地址: {}", addr);
    }
    let capacity = parse_ckb_amount(amount)?;
    if capacity < MIN_OCCUPIED_CAPACITY {
        bail!(
            "收款金额 {} CKB 低于输出最低占用容量 {} CKB",
            amount,
            MIN_OCCUPIED_CAPACITY / CKB
        );
    }
    let lock = Script::from(&address);
    Ok((lock, capacity, address.to_string()))
}

fn sighash_cell_dep(rpc: &str) -> Result<CellDep> {
    let client = CkbRpcClient::new(rpc);
    let genesis_json = client
        .get_block_by_number(0.into())
        .context("读取创世块失败")?
        .context("创世块不存在")?;
    let genesis = BlockView::from(genesis_json);
    let resolver =
        DefaultCellDepResolver::from_genesis(&genesis).context("从创世块解析系统脚本失败")?;
    let script_id = ScriptId::new_type(SIGHASH_TYPE_HASH);
    let (dep, _dep_name) = resolver
        .get(&script_id)
        .with_context(|| format!("创世块中找不到 sighash cell dep: {:?}", script_id))?;
    Ok(dep.clone())
}

fn load_or_fetch_cell_dep(cli: &Cli) -> Result<CellDep> {
    if let Some(path) = &cli.cell_dep_file {
        let text = fs::read_to_string(path)
            .with_context(|| format!("无法读取 cell dep 文件 {:?}", path))?;
        let json_dep: json::CellDep =
            serde_json::from_str(&text).context("cell dep 文件解析失败")?;
        Ok(CellDep::from(json_dep))
    } else {
        sighash_cell_dep(&cli.rpc)
    }
}

/// RFC 0026 sighash-all（与 ckb-sdk generate_message 的 single-witness 路径一致）：
/// message = blake256(tx_hash || u64le(init_witness_len) || init_witness)
/// 本验证工具约定每笔交易只有一个输入，witness 即该输入的 WitnessArgs。
fn sign_sighash(tx: TransactionView, key: &SecretKey) -> Result<TransactionView> {
    let input_count = tx.inputs().len();
    if input_count != 1 {
        bail!("本验证工具约定每笔交易恰好一个输入，实际 {} 个", input_count);
    }
    let placeholder = WitnessArgs::new_builder()
        .lock(Some(Bytes::from(vec![0u8; 65])).pack())
        .build();
    let init_witness = placeholder.as_bytes();
    let mut blake2b = new_blake2b();
    blake2b.update(tx.hash().as_slice());
    blake2b.update(&(init_witness.len() as u64).to_le_bytes());
    blake2b.update(&init_witness);
    let mut msg = [0u8; 32];
    blake2b.finalize(&mut msg);
    let message = Message::from_slice(&msg)?;
    let sig = SECP256K1.sign_ecdsa_recoverable(&message, key);
    let (recid, sig_bytes) = sig.serialize_compact();
    let mut lock_bytes = [0u8; 65];
    lock_bytes[..64].copy_from_slice(&sig_bytes);
    lock_bytes[64] = i32::from(recid) as u8;

    let signed_witness = WitnessArgs::new_builder()
        .lock(Some(Bytes::from(lock_bytes.to_vec())).pack())
        .build();
    Ok(tx.as_advanced_builder()
        .set_witnesses(vec![signed_witness.as_bytes().pack()])
        .build())
}

fn tx_fee_for_size(size: usize) -> u64 {
    ((size as u64) * FEE_RATE_PER_KB + 999) / 1000
}

/// 节点计费重量：max(序列化字节数, cycles × DEFAULT_BYTES_PER_CYCLES)，见 ckb-types get_transaction_weight
fn tx_weight(size: usize, cycles: u64) -> u64 {
    const DEFAULT_BYTES_PER_CYCLES: f64 = 0.000_170_571_4_f64;
    std::cmp::max(size as u64, (cycles as f64 * DEFAULT_BYTES_PER_CYCLES) as u64)
}

fn fee_for_weight(weight: u64) -> u64 {
    // 1000 shannons / KW，向上取整到整 KW
    ((weight * FEE_RATE_PER_KB + 999) / 1000) * 1000 / FEE_RATE_PER_KB
}

fn estimate_cycles(rpc: &str, tx: &TransactionView) -> Result<u64> {
    let client = CkbRpcClient::new(rpc);
    let json_tx: json::Transaction = tx.data().into();
    let res = client
        .estimate_cycles(json_tx)
        .context("estimate_cycles 失败：节点拒绝验证该交易")?;
    Ok(res.cycles.value())
}

fn assemble_tx(
    inputs: &[(OutPoint, u64)],
    outputs: &[CellOutput],
    cell_dep: &CellDep,
) -> TransactionView {
    let mut builder = TransactionBuilder::default().cell_dep(cell_dep.clone());
    for (op, _) in inputs {
        builder = builder.input(
            CellInput::new_builder()
                .previous_output(op.clone())
                .build(),
        );
    }
    for output in outputs {
        builder = builder.output(output.clone());
        builder = builder.output_data(Bytes::new());
    }
    builder.build()
}

fn output_capacity(o: &CellOutput) -> u64 {
    let cap: u64 = o.capacity().unpack();
    cap
}

// ---------- live cell 查询 ----------

struct LiveCellInfo {
    outpoint: OutPoint,
    capacity: u64,
}

fn collect_live_cells(indexer: &str, lock: &Script) -> Result<Vec<LiveCellInfo>> {
    let client = IndexerRpcClient::new(indexer);
    let mut cells = Vec::new();
    let mut after: Option<json::JsonBytes> = None;
    loop {
        let search_key = SearchKey {
            script: json::Script::from(lock.clone()),
            script_type: ScriptType::Lock,
            script_search_mode: None,
            filter: None,
            with_data: Some(false),
            group_by_transaction: None,
        };
        let page = client
            .get_cells(search_key, Order::Asc, 100.into(), after.clone())
            .context("索引器 get_cells 调用失败")?;
        for cell in &page.objects {
            if cell.output.type_.is_some() {
                continue;
            }
            if let Some(data) = &cell.output_data {
                if !data.as_bytes().is_empty() {
                    continue;
                }
            }
            let capacity: u64 = cell.output.capacity.into();
            cells.push(LiveCellInfo {
                outpoint: OutPoint::new_builder()
                    .tx_hash(cell.out_point.tx_hash.pack())
                    .index(cell.out_point.index.value() as u32)
                    .build(),
                capacity,
            });
        }
        if page.objects.is_empty() || page.last_cursor.as_bytes().is_empty() {
            break;
        }
        let cursor = page.last_cursor;
        if after.as_ref() == Some(&cursor) {
            break; // 游标不再前进，防御死循环
        }
        after = Some(cursor);
    }
    Ok(cells)
}

// ---------- 输入占用记录 ----------

fn load_occupied(evidence_dir: &PathBuf) -> Vec<String> {
    let path = evidence_dir.join("occupied.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn mark_occupied(evidence_dir: &PathBuf, ids: &[String]) -> Result<()> {
    fs::create_dir_all(evidence_dir)?;
    let mut occupied = load_occupied(evidence_dir);
    for id in ids {
        if !occupied.contains(id) {
            occupied.push(id.clone());
        }
    }
    fs::write(
        evidence_dir.join("occupied.json"),
        serde_json::to_string_pretty(&occupied)?,
    )?;
    Ok(())
}

fn unmark_occupied(evidence_dir: &PathBuf, ids: &[String]) -> Result<()> {
    let mut occupied = load_occupied(evidence_dir);
    occupied.retain(|id| !ids.contains(id));
    fs::write(
        evidence_dir.join("occupied.json"),
        serde_json::to_string_pretty(&occupied)?,
    )?;
    Ok(())
}

fn ensure_inputs_free(evidence_dir: &PathBuf, ids: &[String]) -> Result<()> {
    let occupied = load_occupied(evidence_dir);
    for id in ids {
        if occupied.contains(id) {
            bail!(
                "输入 {} 已被本任务此前的批次占用（见 verify/evidence/occupied.json），拒绝复用",
                id
            );
        }
    }
    Ok(())
}

// ---------- 证据 ----------

#[derive(Serialize, Deserialize, Default)]
struct Evidence {
    tag: String,
    kind: String,
    rpc: String,
    indexer: String,
    wallet_address: String,
    tx_hash: Option<String>,
    /// 签名后的完整交易（发送前持久化，可按原字节重播）
    #[serde(skip_serializing_if = "Option::is_none")]
    signed_tx: Option<json::Transaction>,
    inputs: Vec<serde_json::Value>,
    outputs: Vec<serde_json::Value>,
    change_ckb: Option<f64>,
    fee_shannons: Option<u64>,
    tx_bytes_signed: Option<usize>,
    cycles_estimated: Option<u64>,
    submitted_at: Option<String>,
    tx_status: Option<String>,
    confirmed_at: Option<String>,
    confirmed_block: Option<u64>,
    cycles_onchain: Option<u64>,
    notes: Vec<String>,
}

fn evidence_path(evidence_dir: &PathBuf, tag: &str) -> PathBuf {
    evidence_dir.join(format!("{}.json", tag))
}

fn save_evidence(evidence_dir: &PathBuf, ev: &Evidence) -> Result<PathBuf> {
    fs::create_dir_all(evidence_dir)?;
    let path = evidence_path(evidence_dir, &ev.tag);
    fs::write(&path, serde_json::to_string_pretty(ev)?)?;
    Ok(path)
}

fn load_evidence(evidence_dir: &PathBuf, tag: &str) -> Result<Evidence> {
    let path = evidence_path(evidence_dir, tag);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("找不到证据文件 {:?}，请先构造并广播该批次", path))?;
    Ok(serde_json::from_str(&text)?)
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

// ---------- 命令实现 ----------

fn cmd_gen_key(secrets_path: &PathBuf) -> Result<()> {
    if secrets_path.exists() {
        bail!("secrets 文件 {:?} 已存在，拒绝覆盖已有测试钱包", secrets_path);
    }
    let mut rng = rand::thread_rng();
    let mut gen_key = || loop {
        let mut buf = [0u8; 32];
        rng.fill_bytes(&mut buf);
        if let Ok(key) = SecretKey::from_slice(&buf) {
            return key;
        }
    };
    let wallet_key = gen_key();
    let wallet_lock = key_to_lock(&wallet_key);
    let wallet_addr = lock_to_address(&wallet_lock);

    let recipients: Vec<RecipientSecret> = (1..=4)
        .map(|i| RecipientSecret {
            address: lock_to_address(&key_to_lock(&gen_key())).to_string(),
            note: format!("recipient-{}（仅作链上验证收款地址，密钥本地保存）", i),
        })
        .collect();

    let secrets = Secrets {
        private_key: format!("0x{}", hex::encode(wallet_key.secret_bytes())),
        address: wallet_addr.to_string(),
        recipients,
    };
    if let Some(parent) = secrets_path.parent() {
        fs::create_dir_all(parent)?;
    }
    save_secrets(secrets_path, &secrets)?;
    println!(
        "已生成本任务专用 Pudge 测试钱包（私钥已写入 {:?}，权限 600，未打印）",
        secrets_path
    );
    println!("付款钱包地址: {}", secrets.address);
    for r in &secrets.recipients {
        println!("收款地址: {}  ({})", r.address, r.note);
    }
    Ok(())
}

fn wallet_key(secrets: &Secrets) -> Result<SecretKey> {
    SecretKey::from_slice(&hex::decode(secrets.private_key.trim_start_matches("0x"))?)
        .context("私钥非法")
}

fn cmd_cells(cli: &Cli, secrets: &Secrets) -> Result<()> {
    let lock = key_to_lock(&wallet_key(secrets)?);
    let cells = collect_live_cells(&cli.indexer, &lock)?;
    if cells.is_empty() {
        println!("未发现可用 live cells。");
        return Ok(());
    }
    let total: u64 = cells.iter().map(|c| c.capacity).sum();
    for c in &cells {
        println!(
            "{}  capacity = {} CKB",
            outpoint_id(&c.outpoint),
            c.capacity as f64 / CKB as f64
        );
    }
    println!(
        "共 {} 个普通 CKB live cell，合计 {} CKB",
        cells.len(),
        total as f64 / CKB as f64
    );
    Ok(())
}

/// 通用的构造+签名+（发送前持久化）+（可选）广播+证据落盘流程。
/// 收款输出之外自动补找零；实际手续费恒等于 输入合计 − 全部输出合计，
/// 并以 max_fee_shannons 上限拦截异常费用。
fn build_sign_maybe_send(
    cli: &Cli,
    secrets: &Secrets,
    tag: &str,
    kind: &str,
    inputs: Vec<(OutPoint, u64)>,
    recipients_json: Vec<serde_json::Value>,
    outputs: Vec<CellOutput>,
    max_fee_shannons: Option<u64>,
    send: bool,
) -> Result<()> {
    let input_ids: Vec<String> = inputs.iter().map(|(op, _)| outpoint_id(op)).collect();
    // 该标签已持久化签名交易时，禁止用任何参数（哪怕输入相同）重建并覆盖证据；
    // 只能 resend 保存的原交易，或改用新标签。
    if let Ok(old) = load_evidence(&cli.evidence_dir, tag) {
        if old.signed_tx.is_some() {
            bail!(
                "标签 {} 已持久化签名交易（hash {}），拒绝重建覆盖；请用 resend --tag {} 继续，或改用新标签",
                tag,
                old.tx_hash.clone().unwrap_or_default(),
                tag
            );
        }
    }
    ensure_inputs_free(&cli.evidence_dir, &input_ids)?;

    let key = wallet_key(secrets)?;
    let cell_dep = load_or_fetch_cell_dep(cli)?;
    let input_total: u64 = inputs.iter().map(|(_, c)| c).sum();
    let output_total: u64 = outputs.iter().map(output_capacity).sum();

    // 构造两阶段：先按保守预估费率签一版量出 cycles，再按节点重量公式重算手续费、
    // 重建并重新签名（容量字段定宽，体积不变；签名与费率无关）。
    let build_with_fee = |fee: u64| -> Result<Vec<CellOutput>> {
        let change_capacity = input_total
            .checked_sub(output_total + fee)
            .context("输入容量不足以支付收款 + 手续费")?;
        if change_capacity < MIN_OCCUPIED_CAPACITY {
            bail!(
                "找零 {} CKB 低于最低占用容量 {} CKB",
                change_capacity as f64 / CKB as f64,
                MIN_OCCUPIED_CAPACITY / CKB
            );
        }
        Ok(outputs
            .iter()
            .cloned()
            .chain(std::iter::once(
                CellOutput::new_builder()
                    .lock(key_to_lock(&key))
                    .capacity(change_capacity)
                    .build(),
            ))
            .collect())
    };

    let provisional_fee = tx_fee_for_size(600); // 单输入小额交易体积的下限估计
    let tx_v1 = {
        let outs = build_with_fee(provisional_fee)?;
        sign_sighash(assemble_tx(&inputs, &outs, &cell_dep), &key)?
    };
    let cycles_v1 = estimate_cycles(&cli.rpc, &tx_v1)?;
    // 节点验收时以自身验证 cycles 计费，可能比 estimate_cycles 略高，加 1000 shannons 余量
    let final_fee = fee_for_weight(tx_weight(tx_v1.data().as_bytes().len(), cycles_v1)) + 1000;
    if let Some(cap) = max_fee_shannons {
        if final_fee > cap {
            bail!("实际手续费 {} shannons 超过上限 {} shannons，拒绝构造", final_fee, cap);
        }
    }
    let final_outputs = build_with_fee(final_fee)?;
    // 不变量：实际手续费 == 输入合计 − 全部输出合计（含找零）
    let final_output_total: u64 = final_outputs.iter().map(output_capacity).sum();
    debug_assert_eq!(final_fee, input_total - final_output_total);
    let change_value = input_total - output_total - final_fee;

    let tx = sign_sighash(assemble_tx(&inputs, &final_outputs, &cell_dep), &key)?;
    let tx_bytes = tx.data().as_bytes().len();
    let tx_hash = hex::encode(tx.hash().as_slice());
    let signed_json: json::Transaction = tx.data().into();

    // 广播前用节点验证最终交易的 cycles
    let cycles_estimated = Some(estimate_cycles(&cli.rpc, &tx)?);

    let mut ev = Evidence {
        tag: tag.to_string(),
        kind: kind.to_string(),
        rpc: cli.rpc.clone(),
        indexer: cli.indexer.clone(),
        wallet_address: secrets.address.clone(),
        tx_hash: Some(tx_hash.clone()),
        signed_tx: Some(signed_json.clone()),
        inputs: inputs
            .iter()
            .map(|(op, cap)| {
                json!({
                    "outpoint": outpoint_id(op),
                    "capacity_ckb": *cap as f64 / CKB as f64
                })
            })
            .collect(),
        outputs: recipients_json,
        change_ckb: Some(change_value as f64 / CKB as f64),
        fee_shannons: Some(final_fee),
        tx_bytes_signed: Some(tx_bytes),
        cycles_estimated,
        ..Default::default()
    };

    // 发送前：先持久化签名交易与哈希，再占用输入。之后无论广播结果如何，
    // 都按原哈希查链核对，原输入不会被当作新批次复用。
    save_evidence(&cli.evidence_dir, &ev)?;
    mark_occupied(&cli.evidence_dir, &input_ids)?;

    if !send {
        println!("未广播（未加 --send）。交易哈希: 0x{}", tx_hash);
        println!("证据已保存签名交易原字节；重新加 --send 运行或 resend --tag {} 重放同一交易。", tag);
    } else {
        use ckb_sdk::rpc::RpcError;
        let client = CkbRpcClient::new(&cli.rpc);
        let submitted_at = now_iso();
        match client.send_transaction(signed_json, Some(json::OutputsValidator::Passthrough)) {
            Ok(returned_hash) => {
                let returned = format!("0x{}", hex::encode(returned_hash.as_bytes()));
                if returned != format!("0x{}", tx_hash) {
                    ev.notes.push(format!(
                        "节点返回的哈希 {} 与本地计算 {} 不一致！",
                        returned, tx_hash
                    ));
                }
                println!("已提交交易 0x{}", tx_hash);
                ev.submitted_at = Some(submitted_at);
            }
            Err(RpcError::Rpc(e)) => {
                if e.message.contains("Duplicate") || e.message.contains("already") {
                    // 节点已知该交易（已在池/链上）：等价于已提交，绝不释放输入
                    ev.notes.push(format!(
                        "节点已持有该交易（{}），视为已提交；输入保持占用",
                        e.message
                    ));
                    println!("交易 0x{} 已在节点池/链上", tx_hash);
                    ev.submitted_at = Some(submitted_at);
                } else {
                    // 节点明确拒绝：交易绝不可能上链，释放输入占用，证据保留可按原哈希复核
                    ev.notes.push(format!("节点明确拒绝广播: {}；已释放输入占用", e));
                    save_evidence(&cli.evidence_dir, &ev)?;
                    unmark_occupied(&cli.evidence_dir, &input_ids)?;
                    bail!("节点拒绝: {}", e);
                }
            }
            Err(e) => {
                // 响应不明（网络层）：交易可能已被节点接收。保持输入占用，
                // 按原哈希查链后使用 resend 重播保存的交易字节。
                ev.notes.push(format!(
                    "广播响应不明: {}；签名交易与哈希已持久化，输入保持占用，按原哈希查链后可用 resend 重播",
                    e
                ));
                save_evidence(&cli.evidence_dir, &ev)?;
                bail!("广播响应不明（证据已保存，输入保持占用）: {}", e);
            }
        }
    }
    let path = save_evidence(&cli.evidence_dir, &ev)?;
    println!(
        "证据已写入 {:?}：fee={} shannons, tx_bytes={}, cycles(estimate)={}",
        path,
        final_fee,
        tx_bytes,
        ev.cycles_estimated.unwrap_or(0)
    );
    Ok(())
}

fn cmd_split(
    cli: &Cli,
    secrets: &Secrets,
    tag: &str,
    input: &str,
    outputs: &[String],
    max_fee_ckb: &str,
    send: bool,
) -> Result<()> {
    if outputs.len() < 2 {
        bail!("拆分至少需要两个输出");
    }
    let lock = key_to_lock(&wallet_key(secrets)?);
    let op = parse_outpoint(input)?;

    // 核对输入确实是钱包的 live cell
    let live = collect_live_cells(&cli.indexer, &lock)?;
    let found = live
        .iter()
        .find(|c| outpoint_id(&c.outpoint) == outpoint_id(&op))
        .with_context(|| format!("输入 {} 不是付款钱包的 live cell", input))?;

    let out_caps: Vec<u64> = outputs
        .iter()
        .map(|s| parse_ckb_amount(s))
        .collect::<Result<_>>()?;
    for (cap, s) in out_caps.iter().zip(outputs) {
        if *cap < MIN_OCCUPIED_CAPACITY {
            bail!(
                "拆分输出 {} 低于最低容量 {} CKB",
                s,
                MIN_OCCUPIED_CAPACITY / CKB
            );
        }
    }
    let out_sum: u64 = out_caps.iter().sum();
    if out_sum + MIN_OCCUPIED_CAPACITY >= found.capacity {
        bail!("拆分输出之和 {} 过大，连找零容量都剩不下", out_sum);
    }
    let max_fee_shannons = parse_ckb_amount(max_fee_ckb)?;

    let outputs: Vec<CellOutput> = out_caps
        .iter()
        .map(|cap| {
            CellOutput::new_builder()
                .lock(lock.clone())
                .capacity(*cap)
                .build()
        })
        .collect();
    let recipients_json: Vec<serde_json::Value> = out_caps
        .iter()
        .map(|cap| {
            json!({"address": secrets.address.clone(), "capacity_ckb": *cap as f64 / CKB as f64})
        })
        .collect();

    build_sign_maybe_send(
        cli,
        secrets,
        tag,
        "split",
        vec![(op, found.capacity)],
        recipients_json,
        outputs,
        Some(max_fee_shannons),
        send,
    )
}

fn cmd_batch(
    cli: &Cli,
    secrets: &Secrets,
    tag: &str,
    inputs: &[String],
    recipients: &[String],
    send: bool,
) -> Result<()> {
    if recipients.len() < 2 {
        bail!("批量交易至少需要两位收款人");
    }
    let lock = key_to_lock(&wallet_key(secrets)?);
    let live = collect_live_cells(&cli.indexer, &lock)?;

    let mut input_cells = Vec::new();
    for id in inputs {
        let op = parse_outpoint(id)?;
        let found = live
            .iter()
            .find(|c| outpoint_id(&c.outpoint) == outpoint_id(&op))
            .with_context(|| {
                format!("输入 {} 不是付款钱包的可用 live cell（可能未确认或已花费）", id)
            })?;
        input_cells.push((op, found.capacity));
    }

    let mut recips = Vec::new();
    let mut recips_json = Vec::new();
    for r in recipients {
        let (script, cap, addr) = parse_recipient(r)?;
        recips.push(
            CellOutput::new_builder()
                .lock(script)
                .capacity(cap)
                .build(),
        );
        recips_json.push(json!({"address": addr, "capacity_ckb": cap as f64 / CKB as f64}));
    }

    let input_total: u64 = input_cells.iter().map(|(_, c)| c).sum();
    let out_total: u64 = recips.iter().map(output_capacity).sum();
    let estimated_fee = 1000u64; // 粗略下限，精确值在构造后得出
    if input_total < out_total + estimated_fee + MIN_OCCUPIED_CAPACITY {
        bail!(
            "输入 {} CKB 不足以支付收款 {} CKB + 手续费 + 找零",
            input_total as f64 / CKB as f64,
            out_total as f64 / CKB as f64
        );
    }

    build_sign_maybe_send(
        cli,
        secrets,
        tag,
        "batch",
        input_cells,
        recips_json,
        recips,
        None,
        send,
    )
}

fn cmd_resend(cli: &Cli, tag: &str) -> Result<()> {
    use ckb_sdk::rpc::RpcError;
    let mut ev = load_evidence(&cli.evidence_dir, tag)?;
    let saved_tx = ev
        .signed_tx
        .clone()
        .with_context(|| format!("证据 {} 没有保存签名交易，无法原字节重播", tag))?;
    let tx_hash = ev.tx_hash.clone().unwrap_or_default();
    // 广播前核对：证据中的输入仍被本标签占用。若已缺失（曾被释放或改派），
    // 说明链上/本地状态与证据不一致，拒绝重播，留待人工核对。
    let ev_inputs: Vec<String> = ev
        .inputs
        .iter()
        .filter_map(|i| i["outpoint"].as_str().map(|s| s.to_string()))
        .collect();
    let occupied = load_occupied(&cli.evidence_dir);
    let missing: Vec<&str> = ev_inputs
        .iter()
        .map(|s| s.as_str())
        .filter(|id| !occupied.contains(&id.to_string()))
        .collect();
    if !missing.is_empty() {
        ev.notes.push(format!(
            "resend 前置核对失败：输入 {:?} 未保持占用，拒绝重播，需人工核对",
            missing
        ));
        save_evidence(&cli.evidence_dir, &ev)?;
        bail!(
            "resend 拒绝：证据输入 {:?} 未处于占用状态（可能被释放或改派），先人工核对链上状态",
            missing
        );
    }
    let client = CkbRpcClient::new(&ev.rpc);
    match client.send_transaction(saved_tx, Some(json::OutputsValidator::Passthrough)) {
        Ok(returned_hash) => {
            let returned = format!("0x{}", hex::encode(returned_hash.as_bytes()));
            ev.notes.push(format!("resend 重播于 {}: 节点返回 {}", now_iso(), returned));
            if returned != format!("0x{}", tx_hash) {
                ev.notes.push(format!("返回哈希与本地 {} 不一致！", tx_hash));
            }
            ev.submitted_at = Some(now_iso());
            save_evidence(&cli.evidence_dir, &ev)?;
            println!("已重播交易 0x{}", tx_hash);
            Ok(())
        }
        Err(RpcError::Rpc(e)) if e.message.contains("Duplicate") || e.message.contains("already") => {
            // 交易已在池/链上：等价于已提交，保持占用
            ev.notes.push(format!("resend: 节点提示交易已在池或链上 ({}), 视为已提交", e.message));
            if ev.submitted_at.is_none() {
                ev.submitted_at = Some(now_iso());
            }
            save_evidence(&cli.evidence_dir, &ev)?;
            println!("交易 0x{} 已在节点池/链上，无需重播", tx_hash);
            Ok(())
        }
        Err(RpcError::Rpc(e)) => {
            // 明确拒绝（非重复）：交易不可能上链，释放输入
            ev.notes.push(format!("resend 被节点明确拒绝（非重复）: {}；已释放输入占用", e));
            save_evidence(&cli.evidence_dir, &ev)?;
            unmark_occupied(&cli.evidence_dir, &ev_inputs)?;
            bail!("resend 被节点拒绝: {}", e)
        }
        Err(e) => {
            ev.notes.push(format!("resend 响应不明: {}; 输入保持占用，可继续按原哈希查链后再试", e));
            save_evidence(&cli.evidence_dir, &ev)?;
            bail!("resend 响应不明: {}", e)
        }
    }
}

fn cmd_status(
    cli: &Cli,
    wallet_lock: Option<&Script>,
    tag: &str,
    wait: u64,
    check_recipients: bool,
) -> Result<()> {
    let mut ev = load_evidence(&cli.evidence_dir, tag)?;
    let tx_hash = ev
        .tx_hash
        .clone()
        .with_context(|| format!("证据 {} 没有 tx_hash", tag))?;
    let client = CkbRpcClient::new(&ev.rpc);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
    loop {
        let resp = client
            .get_transaction(H256::from_str(&tx_hash)?)
            .with_context(|| format!("查询交易 0x{} 的 RPC 调用失败", tx_hash))?;
        match resp {
            Some(tx_status) => {
                let status = serde_json::to_string(&tx_status.tx_status.status)?;
                let status = status.trim_matches('"').to_string();
                println!("tx 0x{}  status = {}", tx_hash, status);
                ev.tx_status = Some(status.clone());
                if status == "committed" {
                    let block_number: u64 = tx_status.tx_status.block_number.unwrap().value();
                    ev.confirmed_block = Some(block_number);
                    ev.confirmed_at = Some(now_iso());
                    // 从区块中取真实 cycles
                    if let Ok(Some((_block, cycles_vec))) =
                        client.get_block_by_number_with_cycles(block_number.into())
                    {
                        // 区块 cycles 列表不含 cellbase，下标 = tx_index - 1
                        let tx_index = tx_status.tx_status.tx_index.unwrap().value() as usize;
                        if tx_index >= 1 {
                            if let Some(c) = cycles_vec.get(tx_index - 1) {
                                ev.cycles_onchain = Some(*c);
                            }
                        }
                    }
                    if check_recipients {
                        let lock = wallet_lock
                            .cloned()
                            .ok_or_else(|| anyhow!("--check-recipients 需要有效钱包密钥"))?;
                        let live = collect_live_cells(&ev.indexer, &lock)?;
                        for out in &ev.outputs {
                            let addr = out["address"].as_str().unwrap_or("");
                            let addr_obj = Address::from_str(addr)
                                .map_err(|e| anyhow!("证据中收款地址非法: {}", e))?;
                            let rlock = Script::from(&addr_obj);
                            if rlock == lock {
                                continue; // 自身输出/找零，不当作外部收款核对（按锁脚本判断，兼容长短地址）
                            }
                            let rcells = collect_live_cells(&ev.indexer, &rlock)?;
                            let expected =
                                (out["capacity_ckb"].as_f64().unwrap_or(0.0) * CKB as f64) as u64;
                            let hit = rcells
                                .iter()
                                .any(|c| (c.capacity as i64 - expected as i64).abs() < 1_000_000);
                            let msg = format!(
                                "收款 {}... 期望 {} CKB -> 链上{}",
                                &addr[..12.min(addr.len())],
                                out["capacity_ckb"],
                                if hit { "已确认可查" } else { "未找到！需人工核对" }
                            );
                            println!("{}", msg);
                            ev.notes.push(msg);
                        }
                        let total_left: u64 = live.iter().map(|c| c.capacity).sum();
                        println!(
                            "付款钱包剩余 live cell 合计 {} CKB",
                            total_left as f64 / CKB as f64
                        );
                    }
                    let path = save_evidence(&cli.evidence_dir, &ev)?;
                    println!(
                        "已确认，区块高度 {}，链上 cycles = {:?}，证据更新至 {:?}",
                        block_number, ev.cycles_onchain, path
                    );
                    return Ok(());
                }
            }
            None => {
                println!("tx 0x{} 在节点上暂不可查（可能正在广播扩散）", tx_hash);
                ev.tx_status = Some("not_found".into());
            }
        }
        if wait == 0 || std::time::Instant::now() >= deadline {
            save_evidence(&cli.evidence_dir, &ev)?;
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(10));
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match &cli.command {
        Commands::GenKey => cmd_gen_key(&cli.secrets),
        Commands::Address => {
            let secrets = load_secrets(&cli.secrets)?;
            println!("{}", secrets.address);
            for r in &secrets.recipients {
                println!("{}", r.address);
            }
            Ok(())
        }
        Commands::SaveCellDep { out } => {
            let dep = sighash_cell_dep(&cli.rpc)?;
            let json_dep = json::CellDep::from(dep);
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(out, serde_json::to_string_pretty(&json_dep)?)?;
            println!("cell dep 已保存至 {:?}", out);
            Ok(())
        }
        Commands::Cells => cmd_cells(&cli, &load_secrets(&cli.secrets)?),
        Commands::Split {
            tag,
            input,
            outputs,
            max_fee_ckb,
            send,
        } => cmd_split(
            &cli,
            &load_secrets(&cli.secrets)?,
            tag,
            input,
            outputs,
            max_fee_ckb,
            *send,
        ),
        Commands::Batch {
            tag,
            inputs,
            recipients,
            send,
        } => cmd_batch(&cli, &load_secrets(&cli.secrets)?, tag, inputs, recipients, *send),
        Commands::Resend { tag } => cmd_resend(&cli, tag),
        Commands::Status {
            tag,
            wait,
            check_recipients,
        } => {
            // 普通 status 只查链上交易状态，不强制读取/校验本地密钥文件；
            // 仅 --check-recipients 需要钱包锁来排除自身找零输出。
            let wallet_lock = if *check_recipients {
                Some(key_to_lock(&wallet_key(&load_secrets(&cli.secrets)?)?))
            } else {
                None
            };
            cmd_status(&cli, wallet_lock.as_ref(), tag, *wait, *check_recipients)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_toml_loads_and_normalizes_to_ckb2021() {
        let dir = std::env::temp_dir().join(format!("pudge-verify-toml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key_hex = "42".repeat(32);
        let short_wallet = "ckt1qyqgjnxwsls9eg6zxuqljvsxs2gqlvn6tnfqyaafxd";
        let long_wallet = "ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsqvffn8g0czu5dprwq0exgrg9yq0kfa9e5sn7yhuu";
        let short_recip = "ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz";
        let long_recip = "ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsqdt4w46h2at4w46h2at4w46h2at4w46h2ctv4n4g";

        let legacy_toml = format!(
            "private_key = \"0x{key_hex}\"\naddress = \"{short_wallet}\"\n[[recipients]]\naddress = \"{short_recip}\"\nnote = \"r1\"\n"
        );
        let p = dir.join("legacy.toml");
        std::fs::write(&p, &legacy_toml).unwrap();
        let s = load_secrets(&p).unwrap();
        assert_eq!(s.address, long_wallet);
        assert_eq!(s.recipients[0].address, long_recip);
        // cmd_status self-output check compares Script: short-encoded self
        // output in old evidence still matches the derived wallet lock.
        let wallet_lock = key_to_lock(&wallet_key(&s).unwrap());
        let short_addr_obj = Address::from_str(short_wallet).unwrap();
        assert_eq!(Script::from(&short_addr_obj), wallet_lock);

        // Wrong wallet address in TOML is refused (not just a parse error).
        let wrong_toml = format!(
            "private_key = \"0x{key_hex}\"\naddress = \"{short_recip}\"\nrecipients = []\n"
        );
        let pw = dir.join("wrong.toml");
        std::fs::write(&pw, wrong_toml).unwrap();
        let err = load_secrets(&pw).err().expect("wrong wallet address must be refused");
        assert!(err.to_string().contains("不一致"), "unexpected error: {err}");
        assert!(!err.to_string().contains(&key_hex), "key leaked in error");

        // Blank wallet address allowed, but mainnet recipient never silently re-encoded.
        let mainnet_recip = "ckb1qyq2h2at4w46h2at4w46h2at4w46h2at4w4sdm5gm7";
        let mainnet_toml = format!(
            "private_key = \"0x{key_hex}\"\naddress = \"\"\n[[recipients]]\naddress = \"{mainnet_recip}\"\nnote = \"r\"\n"
        );
        let pm = dir.join("mainnet.toml");
        std::fs::write(&pm, mainnet_toml).unwrap();
        let err = load_secrets(&pm).err().expect("mainnet recipient must be refused");
        assert!(err.to_string().contains("测试网"), "unexpected error: {err}");

        std::fs::remove_dir_all(&dir).ok();
    }
}
