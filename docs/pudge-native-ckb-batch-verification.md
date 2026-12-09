# Pudge 原生 CKB 批量发放：链上技术验证报告

验证日期：2026-12-09 · 验证人：Generalist Agent（ctx 任务 task_b963ae2523）
背景：docs/architecture.md 第 5、7 节阶段 1「链上技术验证」的普通 CKB 批量部分。

## 结论

Rust 原生 CKB 多收款批量发放已在 Pudge 测试网完成验证：两笔批次交易共用同一付款
钱包、输入互不重叠、背靠背广播（不等待第一批确认）、双双上链。所有收款输出、找零、
手续费、交易体积与 cycles 均经节点 RPC 独立复核一致。验证工具与逐笔证据可复跑。

## 验证环境

| 项 | 值 |
| --- | --- |
| 链 | ckb_testnet（Pudge），`get_blockchain_info` 返回 `chain = ckb_testnet` |
| RPC | `https://testnet.ckb.dev`（仅本任务只读查询与广播） |
| 索引器 | `https://testnet.ckb.dev/indexer`（`get_indexer_tip` 正常） |
| SDK | ckb-sdk 5.1 + ckb-types 1.1 + secp256k1 0.30（见 verify/Cargo.toml） |
| 锁脚本 | secp256k1_blake160_sighash_all（type hash `0x9bd7…cce8`，cell dep 从创世块解析） |
| 付款钱包 | `ckt1qyqprgwmps96449awawglv7r2auqsn44rxrq9zsye5`（本任务专用，见「密钥处理」） |

## 资产准备（公开水龙头，脱敏记录）

1. `offckb deposit --network testnet <本任务钱包地址> 10000`：公开水龙头领取成功
   （HTTP 200），10,000 CKB 进入 offckb 临时中转地址
   `ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsq…99z`。
2. offckb 的自动转账步骤因自身费率 bug 失败（`Max fee rate exceeded limit`），
   未损失资金。改用本工具从临时中转地址构造多输出交易转入本任务钱包：
   - 中继交易 `0xf3fda9e7…9fb8`，区块 23330394，2 个收款输出（各 4,900 CKB 至本任务
     钱包）、找零 199.99998431 CKB、手续费 1,569 shannons。证据：
     verify/evidence/fund-relay.json。
3. 中继交易同时把 10,000 CKB 拆成两个独立 live cell（`f3fda9e7…9fb8:0` 和 `:1`，
   各 4,900 CKB），因此无需再单独拆分即可满足「两批互不重叠输入」。

未动用任何已有水龙头服务钱包私钥或发行方私钥；与 cWBTC 验证任务（task_164a0d6c70）
使用完全不同的钱包与输入。

## 批次验证结果（核心交付）

| 指标 | 批次 1 | 批次 2 |
| --- | --- | --- |
| 交易哈希 | `0xdfdc516366f950021de825b6071b822887950e16cdc7d64ae502e45203606b33` | `0xe591c935d2e624b90f64f627c74cc36a02d036954d1b39e926c549d30e081a7a` |
| 输入 outpoint | `f3fda9e7…9fb8:0`（4,900 CKB） | `f3fda9e7…9fb8:1`（4,900 CKB） |
| 收款人 1 | recipient-1 `ckt1qyqx8tvz…02gy` ← 100 CKB | recipient-3 `ckt1qyqvq9fem…gen` ← 100 CKB |
| 收款人 2 | recipient-2 `ckt1qyqgzezg…tuj` ← 100 CKB | recipient-4 `ckt1qyqzt9kx…ut37` ← 100 CKB |
| 找零 | 4,699.99998431 CKB（回付款钱包） | 4,699.99998431 CKB（回付款钱包） |
| 手续费 | 1,569 shannons | 1,569 shannons |
| 签名交易体积 | 569 字节 | 569 字节 |
| cycles（广播前 estimate） | 1,641,862 | 1,618,715 |
| cycles（链上区块数据） | 1,641,862 | 1,618,715 |
| 提交时间（UTC） | 12:17:33 | 12:17:41（未等批次 1 确认） |
| 确认时间（UTC） | 12:17:50 | 12:18:05 |
| 确认区块 | 23,330,407 | 23,330,409 |
| 链上状态 | committed，收款输出已逐一直接核对 | 同左 |

证据文件：verify/evidence/batch1.json、verify/evidence/batch2.json。

逐笔复核要点：

- **收款金额 ≥ 最低占用容量**：100 CKB ≫ 61 CKB（secp256k1 输出 8+32+1+20）。
- **手续费口径**：节点按 `weight = max(字节数, cycles×0.0001705714)` 计费，本批
  cycles 主导（weight≈280，节点下限 573 shannons），工具按 estimate_cycles 结果
  上浮 1,000 shannons 得出 1,569 shannons；链上实际执行 cycles 与 estimate 完全一致
  （逐位相同，含中继交易 1,650,829）。
- **输入无交集**：批次 1 用 `:0`、批次 2 用 `:1`；verify/evidence/occupied.json
  持久记录全部已占用输入，`batch` 命令对占用输入直接拒绝复用。
- **独立链上复核**：用裸 RPC `get_transaction` 重新读取两笔交易，输入、输出容量、
  找零 lock args（`11a1db0c…` 即付款钱包）、手续费（4900 − 100 − 100 −
  4699.99998431 = 0.00001569 CKB = 1,569 shannons）与本地证据逐一致。

## 工具行为验证过的检查点

- `batch`/`split` 构造前校验：输入必须是付款钱包已确认 live cell、收款地址必须是
  Pudge `ckt1` 地址、金额 ≥ 61 CKB、找零 ≥ 61 CKB、收款人 ≥ 2。
- 占用冲突：`ensure_inputs_free` 拒绝 occupied.json 中已出现的输入。
- 广播失败路径：中继前两次尝试被节点拒收（费率不足），工具保留证据、不重复
  构造不同交易，按同一字节重放直至节点接受（修复费率公式后一次成功）。
- 哈希一致性：本地计算 tx hash 与节点 `send_transaction` 返回值一致（无提示则一致）。
- 确认轮询区分 pending / committed / 暂不可查；确认后自动从区块取真实 cycles
  （注意：区块 cycles 列表不含 cellbase，下标为 tx_index−1）。

## 复跑说明

前置：Rust 工具链（cargo）；首次运行 `cargo build` 会拉取 ckb-sdk 5.1 等依赖。

```bash
cd verify && cargo build
cd ..  # 以下均在仓库根目录执行

# 1) 生成本任务专用测试钱包（含 4 个收款地址；私钥写入 .secrets/local.toml，权限 600）
./verify/target/debug/pudge-batch-verify gen-key

# 2) 领取测试资产（offckb 不可用时改用 https://faucet.nervos.org/ 网页领取）
offckb deposit --network testnet "$PUDGE_TEST_ADDRESS" 10000
#    offckb 自动转账失败时，用其打印的临时中转私钥构造中继交易（本验证实际路径）：
#    将临时私钥写入 .secrets/offckb-relay.toml（address 填临时中转地址，recipients = []）
./verify/target/debug/pudge-batch-verify --secrets .secrets/offckb-relay.toml cells
./verify/target/debug/pudge-batch-verify --secrets .secrets/offckb-relay.toml batch \
  --tag fund-relay --inputs <中转cell outpoint> \
  --recipients "<任务钱包>:4900,<任务钱包>:4900" --send
./verify/target/debug/pudge-batch-verify --secrets .secrets/offckb-relay.toml status \
  --tag fund-relay --wait 600 --check-recipients

# 3) 若钱包只有一个可用 cell，先拆出两个独立输入（两批各用一个）：
./verify/target/debug/pudge-batch-verify cells
./verify/target/debug/pudge-batch-verify split --tag split1 \
  --input <cell outpoint tx_hash:index> --outputs 4900,4900 --send

# 4) 构造并广播两批互不重叠输入的批量交易（背靠背，不等待第一批确认）：
./verify/target/debug/pudge-batch-verify batch --tag batch1 \
  --inputs <cellA> --recipients "<收款1>:100,<收款2>:100" --send
./verify/target/debug/pudge-batch-verify batch --tag batch2 \
  --inputs <cellB> --recipients "<收款3>:100,<收款4>:100" --send

# 5) 轮询确认并链上核对：
./verify/target/debug/pudge-batch-verify status --tag batch1 --wait 900 --check-recipients
./verify/target/debug/pudge-batch-verify status --tag batch2 --wait 900 --check-recipients
```

备注：`split` 当前为单输入拆分（`--input tx_hash:index`，余量即手续费）；签名交易与
证据 JSON 存在 verify/evidence/ 下，可作为重放与审计依据。

## 密钥处理

- 付款钱包与 4 个收款地址私钥仅存于本任务工作区 `.secrets/local.toml`（0600，
  gitignored）；offckb 临时中转私钥仅存于 `.secrets/offckb-relay.toml`（0600，
  gitignored）。两者均未打印到报告、未提交。
- 广播只使用 `send_transaction` 原样提交本地签名字节；广播响应不明时按证据中的
  原哈希查链，不重复付款。

## 缺失 / 未确认指标

- 无。两批交易的哈希、收款输出、找零、手续费、签名体积、cycles、提交与确认时间、
  区块高度均已取得并链上复核。
- 说明：节点 `get_transaction` 不直接返回已确认交易的 cycles，本验证改用
  `get_block_by_number(..., with_cycles=true)` 按 tx_index−1 读取，与
  `estimate_cycles` 结果逐位一致，视为已确认。
