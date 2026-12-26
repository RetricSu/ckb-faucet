# 线上 CKB 热钱包本地 replenish 实测报告

- 实测日期（UTC）：2026-12-26
- 任务分支：`ctx/task-b7c55d091f`（基于 `main` merge commit `5e57c85`，包含 `replenish` 功能 commit `6e14307`）
- 执行二进制：worktree 本地源码构建 `faucet/target/debug/faucet-ops`（`cargo build --locked --manifest-path faucet/Cargo.toml --bin faucet-ops`），未修改任何受 Git 跟踪的源码、测试、配置或文档。
- 测试网络：Pudge 测试网 `ckb_testnet`（`get_blockchain_info.chain == "ckb_testnet"`，CLI 内置 genesis 门禁通过）。

## 1. 结论

**跑通。** 使用本地外部出资钱包（非热钱包私钥、无需停服、无需 `--sender-paused-ack`、无需 `--db`）执行 `faucet-ops replenish`，向线上原生 CKB 热钱包一笔直转 2 枚各 5,000 CKB 的普通 CKB cell，交易已真实上链 `committed`，满 4 确认（核验时已达 10 个确认）后被公共 indexer 收录，逐枚 `get_live_cell` 确认 `live`、lock 精确匹配热钱包、`type=null`、`data="0x"`、容量精确 5,000 CKB；找零正确回到出资钱包自身 lock。补货后线上 `/healthz` 与 `/api/config` 均正常。

## 2. 参与地址与 lock

- 线上原生 CKB 热钱包（目标 `--to` 与 `--protect-address`）：
  - 地址：`ckt1qyqrxwqhtskwff7rnzum2qdkqxz7dgshc4dqn0qk6p`
  - lock：`code_hash=0x9bd7e06f3ecf4be0f2fcd2188b23f1b9fcc88e5d4b65a8637b17723bbda3cce8`，`hash_type=type`，`args=0x3338175c2ce4a7c398b9b501b60185e6a217c55a`
  - 已由 `ckb-cli util address-info` 复核；并用线上近期已确认 claim（id=36，`0x3c673ea03e700fcacf7e286174d95ff559bce8e98bcd27a46dbdcc30c445cc9b`）输入 prev_tx 输出 lock 交叉确认该 lock 仍是线上当前发放钱包。
- 线上 cWBTC 热钱包（仅作 `--protect-address` 保护，未向其打款）：
  - 地址：`ckt1qyqtscf9rpxx9c3skqq4q2ev7pw03rdafwtqa69mru`（lock args `0xb86125184c62e230b001502b2cf05cf88dbd4b96`）
- 本地外部出资钱包（`--secrets /tmp/replenish-devnet-keys/source-funding.json`）：
  - 长地址（签名来源）：`ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsqvwg2cen8extgq8s5puft8vf40px3f599cytcyd8`
  - 短地址：`ckt1qyqgus43nx0jvksq0pgrcjkwcn27zdzng2tsaznglu`
  - lock args：`0x8e42b1999f265a0078503c4acec4d5e134534297`，与两个线上热钱包 lock 均不同；文件权限复核为 `0o600`。

## 3. 预检摘要（只读）

- 线上 GET（仅 GET，全程未发任何 POST/PUT/DELETE）：
  - `/healthz` → HTTP 200 `{"status":"ok"}`
  - `/api/config` → HTTP 200 `mode=pudge-real`、`network=ckb_testnet`、`assets=["ckb","cwbtc"]`
  - `/api/claims/history` → 返回的近期 20 条记录全部 `confirmed`（无 `rejected` / `failed` 堆积）。
- 出资钱包 indexer 全量扫描（`with_data=true`）：共 448 枚 live cell，其中**纯普通 CKB（`type=null` 且 `data=0x`）恰好 4 枚**，且均已确认 ≥4 块：
  - `0x0a8a22145475f4edd8038e151c4e11ea88013080ce1ca2ed71530abd93924cd3:0x1`：47,049.99784315 CKB（4,704,999,784,315 shannons）
  - `0xe50e7c57ad7f855b729f69a17d7f474884da0da4911cef34a25c3e53a982d3c9:0x1`：9,334.99996163 CKB
  - `0x19ac0c282ff99d59b62aab7e41bec05b26fde61b6709c8aaddfbe7ec56693593:0x2`：157.99994792 CKB
  - `0x72d6c0eba8e1042348c171817a92197f1ef94c65b948be4c16b01d80b3225f7b:0x1`：127.99499354 CKB
  - 4 枚合计 56,670.99274624 CKB；其余 444 枚为带 `type` 或带非空 `data` 的非普通 cell，全部被 CLI 自动跳过（CLI 日志：`444 枚出资钱包 cell 未纳入自动选币`），未花费任何代币 cell。
  - 注：预检执行 `faucet-ops cells` 时因该钱包含大量非普通 cell、CLI 对每枚 cell 调 2 次 `get_live_cell` 且串行较慢，在 120s 命令超时前已输出大部分列表；随后用 indexer `with_data=true` 精确筛选出 4 枚普通 cell 并完成核对，未重跑 `cells` 全量节点校验。

## 4. 实际执行命令与结果

### 4.1 Dry-run（零副作用，exit 0）

```bash
TAG=replenish-local-20261226-052923
EVIDENCE_DIR="<worktree绝对路径>/evidence/replenish-live-20261226T052923Z"
faucet/target/debug/faucet-ops replenish \
  --secrets /tmp/replenish-devnet-keys/source-funding.json \
  --to ckt1qyqrxwqhtskwff7rnzum2qdkqxz7dgshc4dqn0qk6p \
  --asset ckb \
  --outputs 5000,5000 \
  --max-fee-ckb 0.01 \
  --protect-address ckt1qyqrxwqhtskwff7rnzum2qdkqxz7dgshc4dqn0qk6p \
  --protect-address ckt1qyqtscf9rpxx9c3skqq4q2ev7pw03rdafwtqa69mru \
  --rpc https://testnet.ckb.dev \
  --indexer https://testnet.ckb.dev/indexer \
  --evidence-dir "$EVIDENCE_DIR" \
  --tag "$TAG"
```

Dry-run 核对通过：
- 签名来源钱包为外部出资钱包长地址（非热钱包）；目标地址为线上 CKB 热钱包。
- 选中 1 枚普通输入 `0a8a2214...24cd3:1`（47,049.99784315 CKB）。
- 输出 1、2 各 `5000.00000000 CKB token=None -> destination`；输出 3 `37049.99781610 CKB token=None -> self`（≥61 CKB）。
- 预计手续费 `2705 shannons (0.00002705 CKB)` ≤ `0.01 CKB`。
- dry-run 后未生成 `<tag>.json` 证据文件、未广播。

### 4.2 正式发送（全任务仅执行这一次 `--send`，exit 0）

与 dry-run 完全相同的参数原样追加 `--send`（未加 `--sender-paused-ack`、未加 `--db`）：

```bash
faucet/target/debug/faucet-ops replenish \
  --secrets /tmp/replenish-devnet-keys/source-funding.json \
  --to ckt1qyqrxwqhtskwff7rnzum2qdkqxz7dgshc4dqn0qk6p \
  --asset ckb \
  --outputs 5000,5000 \
  --max-fee-ckb 0.01 \
  --protect-address ckt1qyqrxwqhtskwff7rnzum2qdkqxz7dgshc4dqn0qk6p \
  --protect-address ckt1qyqtscf9rpxx9c3skqq4q2ev7pw03rdafwtqa69mru \
  --rpc https://testnet.ckb.dev \
  --indexer https://testnet.ckb.dev/indexer \
  --evidence-dir "$EVIDENCE_DIR" \
  --tag "$TAG" \
  --send
```

结果：原子落盘 `<tag>.json` 后广播成功，`send` 退出码 0。

### 4.3 状态跟踪与确认

```bash
faucet/target/debug/faucet-ops status --tag "$TAG" --wait 600 \
  --evidence-dir "$EVIDENCE_DIR" \
  --rpc https://testnet.ckb.dev \
  --indexer https://testnet.ckb.dev/indexer
```

- `status` 退出码 0：前 5 次轮询为 `Pending`，第 6 次为 `Committed`；证据 JSON 中 `last_status = "Committed"`、`sent = true`。
- `.pending/ckt1qyqgus43nx0jvksq0pgrcjkwcn27zdzng2tsaznglu.json` 内容已自动清回 `{}`；目录下仅残留一个 0 字节 `.lock-ckt1qyqgus43nx0jvksq0pgrcjkwcn27zdzng2tsaznglu` 文件（按任务要求保留真实状态，未删除）。

## 5. 链上独立核验（公共 RPC / Indexer）

- `tx_hash`：`0x47b10a635bc9c79e2ac076d0ee7e1f5cfc5bc36064b248146aba024228ac61c8`
  - 本地从证据 `tx_hex` 解析 molecule `Transaction.raw()` 并以 `ckb-default-hash` blake2b-256 重算哈希，与 `tx_hash` 完全一致。
- `get_transaction`：`tx_status.status = committed`
- 所在区块：`tx_block = 23510871`（区块 hash `0x141d58e03305ee41be486e22e31869a3387daf0ad7eab51d25cc92a610745387`）
- 确认数：确认深度检查时 `indexer_tip_block = 23510881`，确认数 `10`（≥4；此前轮询在 tip=23510878 时已达 7 个确认，且 indexer `get_cells` 已包含本交易 `0x0`、`0x1` 两枚新 outpoint）。
- 容量守恒与手续费：
  - 输入容量合计：`4,704,999,784,315` shannons
  - 输出容量合计：`4,704,999,781,610` shannons
  - 实际手续费：`2705` shannons = `0.00002705` CKB，与证据 `fee_shannons` 一致，远低于上限 `0.01 CKB`（`1,000,000` shannons）。

### 5.1 两枚热钱包新 cell 与找零 cell 的 `get_live_cell` 结果

| 角色 | Outpoint (`tx_hash:index`) | `status` | 容量 (CKB) | 容量 (shannons) | `type` | `data` | lock 归属 |
|---|---|---|---:|---|---|---|---|
| 目标输出 0 | `0x47b10a635bc9c79e2ac076d0ee7e1f5cfc5bc36064b248146aba024228ac61c8:0x0` | `live` | 5,000 | 500,000,000,000 | `null` | `0x` | 线上 CKB 热钱包（args `0x3338...c55a`） |
| 目标输出 1 | `0x47b10a635bc9c79e2ac076d0ee7e1f5cfc5bc36064b248146aba024228ac61c8:0x1` | `live` | 5,000 | 500,000,000,000 | `null` | `0x` | 线上 CKB 热钱包（args `0x3338...c55a`） |
| 找零输出 2 | `0x47b10a635bc9c79e2ac076d0ee7e1f5cfc5bc36064b248146aba024228ac61c8:0x2` | `live` | 37,049.99781610 | 3,704,999,781,610 | `null` | `0x` | 外部出资钱包自身 lock（args `0x8e42...4297`） |

- 找零回到出资钱包自身 lock，未错误打入热钱包，金额 37,049.99781610 CKB ≥ 61 CKB。
- 热钱包普通 CKB live cell 变化（indexer 全量分页 + 逐枚 `get_live_cell` 核验 `live` / `type=null` / `data=0x`）：
  - 补前：**3 枚**，总容量 **4,269,999.99959959 CKB**
  - 补后：**5 枚**（原 3 枚 outpoint 全部仍在），总容量 **4,279,999.99959959 CKB**
  - 净变化：**+2 枚独立普通 cell，+10,000 CKB**（在补前 3 枚未被线上发送器花掉的前提下精确增加）。
- 补后线上健康检查：
  - `GET /healthz` → HTTP 200 `{"status":"ok"}`
  - `GET /api/config` → HTTP 200 `mode=pudge-real`、`network=ckb_testnet`、`assets=["ckb","cwbtc"]`

## 6. 未验证边界与运维注意点

1. **验证范围边界**：本次验证的是「本地外部出资 → 线上 CKB 热钱包免停服直转入账，并在满 4 确认后成为可花普通 UTXO」。**未验证**「线上因缺货导致发送队列停滞 → 补仓后发送器自动消化并恢复发放」的断粮恢复闭环（当前线上无排队积压，且按授权要求未向线上提交任何领取单）。
2. **镜像版本**：`replenish` 已合入 `main`（commit `6e14307`、merge `5e57c85`），但尚未包含在已发布的 `v0.1.7` 运维镜像中；在部署机/线上直接用 GHCR `v0.1.7` 镜像运行会找不到该子命令，需等下次发版或本地构建二进制。
3. **cWBTC 代币缺口未开放**：`--asset cwbtc` 的代币多输出补仓尚未实现；cWBTC 代币库存缺口仍需人工转代币 cell。本次只验证了普通 CKB 补仓（可给原生 CKB 热钱包补可发放 CKB，也可给 cWBTC 热钱包补普通 CKB 容量/手续费 cell）。
4. **无自动补仓守护**：服务守护进程本身不会自动执行补仓，仍需值班人员或授权人显式触发 CLI。
5. **测试出资钱包属性**：本次本地出资文件是公开已知私钥的 offckb 默认测试账户 JSON，仅适合无现金价值的测试网验证；正式长期运维应改用专用、受控的外部出资钱包，并将 `.pending` 台账与 evidence 目录固定在持久化存储路径（注意本次 `.pending` 是按 `--evidence-dir` 隔离的本地台账，线上发送器本身不会读取该台账）。

## 7. 私钥与仓库卫生检查

- 脚本读取 `/tmp/replenish-devnet-keys/source-funding.json` 的 `private_key` 字段，检查其原文、去 `0x`、大写/小写 hex 变体，断言均未出现在本 evidence 目录任何文件、报告文件或 `git diff` / 暂存 diff 中。
- 私钥全程未打印、未复制进工作区。
- 未修改任何受 Git 跟踪的文件；只提交新增的证据 JSON（预检快照、`<tag>.json` 交易证据、链上核验 JSON）与本报告到任务分支，未 push、未开 PR、未部署。
- 本地未提交的辅助日志（`dry-run.log`、`send.log`、`status-wait.log`、退出码 txt）与 `.pending/` 目录保留在任务 worktree 中作为现场记录，未纳入 commit。
- 公共 RPC 调用预算：除预检 `faucet-ops cells` 的只读逐 cell 查询外，其余自建脚本全部串行低速请求（自建核验脚本单次仅十几次 RPC + indexer 调用），未做任何并发洪峰；线上 HTTP 全程只读 GET，总 GET 次数远少于 30 次上限（约 8 次）。
