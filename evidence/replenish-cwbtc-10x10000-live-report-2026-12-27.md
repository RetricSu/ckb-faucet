# 线上 cWBTC 热钱包第二次 replenish 实测报告（10 枚 × 10,000 cWBTC = 10 万 cWBTC）

- 实测日期（UTC）：2026-12-27
- 任务分支：`ctx/task-343feef3c0`（基于 `origin/main` `443fc08`，已包含 `v0.1.9` 升版与 PR #32 `replenish --asset cwbtc`）
- 执行二进制：worktree 本地源码构建 `faucet/target/debug/faucet-ops`（`cargo build --locked --manifest-path faucet/Cargo.toml --bin faucet-ops`）
- 网络：Pudge 测试网 `ckb_testnet`（CLI 创世哈希门禁通过）
- 线上服务：`https://faucet-new.nervos.org`（全程仅 GET，未提交领取单、未停服、未使用热钱包私钥、未触碰线上数据库）

## 1. 结论

**跑通。** 按用户指定「减少 cell 数量为 10 枚、UDT 总数额保持 100,000 cWBTC 不变」，使用 `faucet-ops replenish --asset cwbtc --count 10 --token-amount 10000 --cell-capacity 200` 向线上专用 cWBTC 热钱包一笔转入 **10 枚各 10,000 cWBTC、各携带 200 CKB 容量的代币 cell（合计精确 100,000 cWBTC）**。交易已上链 `committed`（区块 `23522267`），核验时已达 **6 个确认**（满 4 确认），10 枚新 outpoint 均被公共 indexer 收录、逐枚在两个独立公共 RPC `get_live_cell` 确认 `live` 且满足线上发送器 `live_candidates` 全部筛选条件。

线上 cWBTC 热钱包代币 cell 由 **5 枚 → 15 枚**、代币总额由 **40,000 → 140,000 cWBTC**（净增 **+100,000 cWBTC**，补前 5 枚原有 cell 全部仍 `live`、窗口内未被发送器消耗）。代币净增发/净烧毁 = **0**，找零全部回到出资钱包，线上服务健康检查正常。

## 2. 参数调整原因（前序 `count=100` dry-run 未通过容量预检）

用户先前指定 `--count 100 --token-amount 1000`（10 万 cWBTC）。在 `cell-capacity 200` 下 100 枚目标容量为 `20,000 CKB`，CLI dry-run 精确计算需要出资钱包提供 **20,061.000006 CKB** 普通 CKB（含找零下限与预置手续费），而当时出资钱包只有 **5,453.99869323 CKB** 普通 CKB + 1 枚 **146 CKB** 容量的代币 cell（`conf=403`），dry-run 报 `普通 CKB 容量不足` 拒绝（`rc=1`，零落盘、零签名、零广播）；即使压到最低 `--cell-capacity 146` 也需 `14,661.000006 CKB` 普通 CKB，同样不足。

按用户随后确认的替代方案，保持 UDT 总量 **100,000 cWBTC** 不变、将枚数降为 **10 枚**（即 `--token-amount 10000` 每枚 10,000 cWBTC），目标容量总额降为 **2,000 CKB**。dry-run 一次通过（`rc=0`），参数为：
- `--asset cwbtc --count 10 --token-amount 10000 --cell-capacity 200 --max-fee-ckb 0.01`
- `--secrets /Users/retric/Desktop/cwbtc-source-funding.json`（`0600`）
- `--to ckt1qyqtscf9rpxx9c3skqq4q2ev7pw03rdafwtqa69mru`
- `--protect-address ckt1qyqtscf9rpxx9c3skqq4q2ev7pw03rdafwtqa69mru --protect-address ckt1qyqrxwqhtskwff7rnzum2qdkqxz7dgshc4dqn0qk6p`
- `--tag replenish-cwbtc-10x10000-20261227-064216`

说明：CLI 证据 `<tag>.json` 中的 `rpc` 字段为本机临时 loopback 只读重试转发代理地址（上游 `https://testnet.ckbapp.dev/`，`send_transaction` 单次不重试），用于规避本机代理链路对公网 HTTPS 的间歇性 TLS 重置；代理已在 `status` 确认后停止。独立核验全部通过 `curl` 直连公共节点 `https://testnet.ckb.dev` 与 `https://testnet.ckbapp.dev/` 完成。

## 3. Dry-run 计划与正式发送结果

- Dry-run（`exit 0`，未生成 `<tag>.json`、未广播）：
  - 来源签名钱包：`ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsq0wfajkuuyect8g584f0m8qejp489zrkmq2d6ls6`（外部出资钱包，lock args `0xee4f656e7099c2ce8a1ea97ece0cc83539443b6c`）。
  - 输入 2 枚：`0x9987747163958bc29337cfd6d8bbc5f8bb713e86c6ba91757bebc59487be8cd1:0x2`（146 CKB 代币 cell）与 `:0x3`（5,453.99869323 CKB 普通 CKB cell）。
  - 输出 12 枚：前 10 枚（index `0x0`..`0x9`）各 `10,000 cWBTC`（`1,000,000,000,000` base）@ `200 CKB` → `destination`（目标热钱包）；输出 index 10 为代币找零 `340282366920938463463340593267568211455` base @ `146 CKB` → `self`；输出 index 11 为普通 CKB 找零 `3,453.99865529 CKB` → `self`。
  - 预计手续费 `3,794 shannons (0.00003794 CKB)` ≤ `0.01 CKB`。
- 正式发送（全任务仅一次 `--send`，`exit 0`）与 `status --wait 600`（`exit 0`）：
  - `tx_hash`：`0x7690dba3b6e55cea62fa85a225805b07f2bff20379c9e76f120ccf0914d0a666`（与 dry-run 预演哈希一致）。
  - 一次 `Pending` 轮询后 `Committed`；证据 `last_status = "Committed"`、`sent = true`；`.pending` 对应台账已自动清回 `{}`。

## 4. 链上独立核验

- `tx_hash` 经 molecule `raw` + `ckb-default-hash` blake2b-256 重算一致；`https://testnet.ckb.dev` 与 `https://testnet.ckbapp.dev/` 的 `get_transaction` 均为 `committed`、区块哈希一致。
- 区块高度 `23522267`（hash 见 `chain-verification.json`），核验时确认数 **6**（≥4，且 `block_number + 4 <= indexer_tip`）。
- 两枚输入 outpoint `get_live_cell` 均返回 `null`（已消耗）。
- 10 枚目标输出（`:0x0` 至 `:0x9`）：
  - 两个独立公共 RPC `get_live_cell` 均为 `live`，`lock`、`capacity`、`data` 与链上交易输出完全一致；
  - lock 为线上 cWBTC 热钱包（args `0xb86125184c62e230b001502b2cf05cf88dbd4b96`）；type 为固定 Pudge cWBTC xUDT（`code_hash=0x25c29dc3…0975bb`、`hash_type=type`、`args=0x9a108653…00000000`）；`data` 16 字节 LE 精确为 `1,000,000,000,000` base（`10,000 cWBTC`）；容量精确 `200 CKB`（`20,000,000,000` shannons）；
  - `eligible_in_online_sender_live_candidates` 全部为 `true`。
- 两枚找零输出（index 10 代币找零 146 CKB、index 11 普通 CKB 找零 3,453.99865529 CKB）均 `live` 且 lock 只回到出资钱包（`0xee4f…3b6c`），目标热钱包未收到找零。
- 守恒：
  - 代币输入总额 `340282366920938463463340603267568211455` base == 输出代币总和（`10 × 1,000,000,000,000` 目标 + 找零），净增发/净烧毁 = `0`。
  - 手续费 = 输入容量 − 输出容量 = **`3,794` shannons（`0.00003794 CKB`）**，与证据 `fee_shannons` 一致，远低于 `0.01 CKB` 上限。
- 热钱包库存变化（indexer 全量扫描 + 原有 cell 逐一 `get_live_cell`）：
  - 代币 cell：**5 枚 → 15 枚**（补前 5 枚全部仍 live，窗口内消耗 0 枚；新增恰好本交易 10 枚 outpoint）；
  - cWBTC 代币总额：**40,000 → 140,000 cWBTC**（净增 **+100,000 cWBTC**）；
  - 普通 CKB cell 仍为 1 枚（热钱包普通 CKB 未被花费）。
- 补后线上服务（仅 GET）：`/healthz` = `{"status":"ok"}`，`/api/config` = `mode=pudge-real`、`network=ckb_testnet`、`assets=["ckb","cwbtc"]`，近期 20 条领取记录全部 `confirmed`。

## 5. 密钥文件留存与隐私说明（按用户要求）

- 本次给后续人工操作准备的密钥 JSON **保留未删**，位置：
  - `/Users/retric/Desktop/cwbtc-source-funding.json`
  - 权限 `0600`（`-rw-------`），字段为 `{"private_key": "0x…", "address": "ckt1qzda0cr…ls6"}`（符合 `docs/faucet-ops-cli.md` 的 `load_secrets` 格式），位于桌面根目录、不在任何 Git 仓库内。
  - 本次直接用它作为 `--secrets` 跑通了 dry-run、`--send` 与确认；文件内容与权限在任务后保持原样，留给用户自行加密。
- 私钥值全程未打印到上下文、日志或终端，未写入仓库或证据 JSON。任务后对整个 worktree 全部文件做了私钥 hex 变体（带/不带 `0x`、大小写）扫描，**零命中**。
- 提醒：CLI 不直接读取加密 keystore；用户加密后日常存放密文即可，后续手动操作时需临时解密出 `0600` 的裸 hex JSON 供 `--secrets` 使用，用完删除临时明文文件。

## 6. 纳入提交的证据文件

目录 `evidence/replenish-cwbtc-10x10000-live-20261227T064216Z/`：
- `precheck-and-before.json`：补前线上健康状态、出资钱包与目标热钱包库存快照。
- `replenish-cwbtc-10x10000-20261227-064216.json`：CLI 原子落盘的交易证据（`<tag>.json`）。
- `chain-verification.json`：补后独立链上核验与线上服务健康检查结果。

本地未跟踪保留的现场文件（不纳入 commit）：`dry-run.log`、`send.log`、`status-wait.log`、`.pending/`。
