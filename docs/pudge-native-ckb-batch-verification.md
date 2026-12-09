# Pudge 原生 CKB 批量发放：链上技术验证报告

验证日期：2026-12-09 · 验证人：Generalist Agent（ctx 任务 task_b963ae2523）
背景：docs/architecture.md 第 5、7 节阶段 1「链上技术验证」的普通 CKB 批量部分。

## 结论

Rust 原生 CKB 多收款批量发放已在 Pudge 测试网完成验证：两笔批次交易共用同一付款
钱包、输入互不重叠、背靠背广播（不等待第一批确认）、双双上链。所有收款输出、找零、
手续费、交易体积与 cycles 均经节点 RPC 独立复核一致。验证工具与逐笔证据可复跑；
发送前持久化、响应不明处理和原字节重播路径已用模拟 RPC 演示验证。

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
- **手续费口径（大小主导）**：节点计费重量
  `weight = max(序列化字节数, cycles × 0.0001705714)`（ckb-types
  `get_transaction_weight`），费率 1000 shannons/KW。本批交易含 witness 的完整
  体积 569 字节，cycles 折算仅约 280，**大小主导**：weight=569。工具按
  `estimate_cycles` 测算后加 1,000 shannons 余量，实收 1,569 shannons。链上实际
  执行 cycles 与 estimate 逐位一致（含中继交易 1,650,829）。
- **早期拒收与修费**：中继交易最初两次广播被节点拒收（`PoolRejectedTransactionByMinFeeRate`），
  原因是初版费率公式按**不含 witness 的**交易体积（367 字节）计费，低于节点下限
  573 shannons（节点按完整含 witness 交易的重量计费）。修复为上述重量公式（对完整
  签名交易取 max(体积, cycles 折算)）加余量后，同一交易调整找零、重新签名即通过——容量字段
  定宽，费率调整不改变交易体积。此过程未产生任何链上重复付款。
- **输入无交集**：批次 1 用 `:0`、批次 2 用 `:1`；verify/evidence/occupied.json
  持久记录全部已占用输入，`batch` 命令对占用输入直接拒绝复用。
- **独立链上复核**：用裸 RPC `get_transaction` 重新读取两笔交易，输入、输出容量、
  找零 lock args（`11a1db0c…` 即付款钱包）、手续费（4900 − 100 − 100 −
  4699.99998431 = 0.00001569 CKB = 1,569 shannons）与本地证据逐一一致。

## 发送安全语义（已实现 + 模拟演示）

工具按「先持久化、后占用、再广播」的顺序工作：

1. 构造并签名后，先把**完整签名交易 JSON 与 tx_hash 写入证据文件**，再占用输入
   （occupied.json），最后才调用 `send_transaction`。
2. **标签不可变**：一个标签一旦持久化了签名交易，`batch`/`split` 再运行时会拒绝
   重建覆盖——即使输入相同、只改收款地址或金额也不行。该标签只能 `resend` 保存的
   原交易，或改用新标签。dry-run（无 `--send`）同样会持久化，因此 dry-run 之后的
   发送动作请走 `resend`。
3. 广播**响应不明**（网络层错误，交易可能已被节点接收）：证据与哈希已在盘上、
   输入保持占用（不会作为新批次复用），按原哈希查链后用 `resend --tag` 重播保存的
   原字节。
4. 节点**明确拒绝**（JSON-RPC 错误响应，交易绝不可能上链）：释放输入占用，证据
   保留供审计。节点返回**已知/重复**（Duplicate、已在池或链上）时不视为拒绝，
   按已提交处理且**不释放输入**。
5. `resend --tag` 只发送证据中保存的签名交易；广播前先核对证据中的输入仍处于
   占用状态（缺失则拒绝重播，留待人工核对，防止把已被改派的输入重新广播）。

模拟 RPC 演示（verify/mock_rpc.py + verify/mock_demo.sh，全部假数据、不触达真实
网络；证据写入 mktemp 临时目录并随退出清理，只终止脚本自己启动的 mock 进程）覆盖
六条路径，实测结果：

| 场景 | 命令 | 实测结果 |
| --- | --- | --- |
| 响应不明 | `batch --send`（mock 断连） | 报错退出；证据已含 signed_tx+hash；输入保持占用 |
| 同标签改收款重建 | 同 tag 换收款地址再 `--send` | 拒绝并提示走 resend；断言通过：哈希、签名交易、输出均未变，输入仍占用 |
| 原字节重播 | `resend --tag mock-unclear`（mock 回正确哈希） | 重播成功、哈希一致；`status` 确认 committed |
| 明确拒绝 | `batch --send`（mock 返回 jsonrpc 错误） | 输入占用被释放，证据保留拒绝原因 |
| 拆分找零 | `split --outputs 4900,4900 --max-fee-ckb 0.01` | 余量 199.99998431 CKB 作找零；fee=1,569 shannons == 输入−输出−找零，≤ 上限 |
| 已知/重复 | `batch --send`（mock 返回 Duplicate 错误） | 视为已提交（exit 0）；输入保持占用不释放 |

## 复跑说明

前置：Rust 工具链（cargo）；首次 `cargo build` 拉取 ckb-sdk 5.1 等依赖。以下均在
仓库根目录执行。**复跑用独立证据目录**：第 0 步定义 `EVDIR` 后，每条命令都显式带
`--evidence-dir "$EVDIR"`，不会触碰本报告的实测 JSON（verify/evidence/）。

```bash
cd verify && cargo build
cd ..

# 0) 独立证据目录 + 可选：缓存 sighash cell dep（之后构造交易不再访问创世块）
EVDIR=verify/evidence-rerun
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" \
  save-cell-dep --out verify/testdata/sighash-cell-dep.json
CD_FILE="--cell-dep-file verify/testdata/sighash-cell-dep.json"   # 可选

# 1) 生成本任务专用测试钱包（含 4 个收款地址；私钥写入 .secrets/local.toml，权限 600）
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" gen-key
PUDGE_TEST_ADDRESS=$(./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" \
  address | head -1)
echo "$PUDGE_TEST_ADDRESS"   # ckt1... 付款钱包地址

# 2) 领取测试资产（offckb 不可用时改用 https://faucet.nervos.org/ 网页领取）
offckb deposit --network testnet "$PUDGE_TEST_ADDRESS" 10000
#    offckb 自动转账失败时，用其打印的临时中转私钥走中继（本验证实际路径）：
#    将临时私钥与中转地址写入 .secrets/offckb-relay.toml（recipients = []）
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" \
  --secrets .secrets/offckb-relay.toml $CD_FILE cells
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" \
  --secrets .secrets/offckb-relay.toml $CD_FILE batch \
  --tag fund-relay --inputs <中转cell outpoint> \
  --recipients "$PUDGE_TEST_ADDRESS:4900,$PUDGE_TEST_ADDRESS:4900" --send
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" \
  --secrets .secrets/offckb-relay.toml status \
  --tag fund-relay --wait 600 --check-recipients

# 3) 若钱包只有一个可用 cell，拆出两个独立输入（余量自动找零回钱包，实收手续费
#    由节点重量公式决定并以 --max-fee-ckb 上限拦截；证据 fee == 输入−输出−找零）：
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" $CD_FILE cells
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" $CD_FILE split \
  --tag split1 --input <cell outpoint tx_hash:index> --outputs 4900,4900 \
  --max-fee-ckb 0.01 --send
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" status \
  --tag split1 --wait 600

# 4) 构造并广播两批互不重叠输入的批量交易（背靠背，不等待第一批确认）：
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" $CD_FILE batch \
  --tag batch1 --inputs <cellA> --recipients "<收款1>:100,<收款2>:100" --send
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" $CD_FILE batch \
  --tag batch2 --inputs <cellB> --recipients "<收款3>:100,<收款4>:100" --send
#    广播响应不明时：按证据里的原哈希查链；确认节点未收后重播保存的原字节：
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" status --tag batch1
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" resend --tag batch1
#    注意：已持久化的标签不可重建覆盖（改参数也不行），只能 resend 或换新标签。

# 5) 轮询确认并链上核对：
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" status \
  --tag batch1 --wait 900 --check-recipients
./verify/target/debug/pudge-batch-verify --evidence-dir "$EVDIR" status \
  --tag batch2 --wait 900 --check-recipients

# 6) 离线模拟演示（可选，不触达真实网络，验证发送安全语义；临时目录自动清理）：
./verify/mock_demo.sh

# 7) 证据一致性离线检查（fee == 输入−收款−找零；两批输入无交集）：
python3 - <<EOF
import json
evdir = "$EVDIR"
for tag in ['batch1', 'batch2']:
    d = json.load(open(f'{evdir}/{tag}.json'))
    inp = round(sum(i['capacity_ckb'] for i in d['inputs']) * 1e8)
    outs = round(sum(o['capacity_ckb'] for o in d['outputs']) * 1e8)
    assert inp - outs - round(d['change_ckb'] * 1e8) == d['fee_shannons'], tag
print('fee consistency OK')
EOF
```

## 密钥处理

- 付款钱包与 4 个收款地址私钥仅存于本任务工作区 `.secrets/local.toml`（0600，
  gitignored）；offckb 临时中转私钥仅存于 `.secrets/offckb-relay.toml`（0600，
  gitignored）。两者均未打印到报告、未提交（已做全库扫描确认）。
- 广播只使用 `send_transaction` 原样提交本地签名字节；广播响应不明时按证据中的
  原哈希查链，用 `resend` 重播保存的原字节，不重复付款。
- 本报告的三笔实测证据（fund-relay、batch1、batch2）早于 signed_tx 字段引入，
  不含签名交易原文；其链上字节可按哈希从任意 Pudge 节点取回。

## 缺失 / 未确认指标

- 无。两批交易的哈希、收款输出、找零、手续费、签名体积、cycles、提交与确认时间、
  区块高度均已取得并链上复核。
- 说明：节点 `get_transaction` 不直接返回已确认交易的 cycles，本验证改用
  `get_block_by_number(..., with_cycles=true)` 按 tx_index−1 读取，与
  `estimate_cycles` 结果逐位一致，视为已确认。
