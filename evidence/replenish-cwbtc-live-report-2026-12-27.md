# 线上 cWBTC 热钱包本地 `--asset cwbtc` replenish 实测报告

- 实测日期（UTC）：2026-12-27
- 任务分支：`ctx/task-343feef3c0`（基于 `main` merge commit `0391320`，已包含 PR #32 的 `replenish --asset cwbtc` 实现 `bb31b8a` / `64ab884` / `e565abf`）
- 执行二进制：worktree 本地源码构建 `faucet/target/debug/faucet-ops`（`cargo build --locked --manifest-path faucet/Cargo.toml --bin faucet-ops`），未修改任何受 Git 跟踪的 Rust 源码、测试或配置。
- 测试网络：Pudge 测试网 `ckb_testnet`（`get_blockchain_info.chain == "ckb_testnet"`，CLI 内置 Pudge 创世哈希门禁通过）。
- 线上服务实例：`https://faucet-new.nervos.org`（全程**仅发 GET 请求**，未向线上提交任何领取单、未暂停/重启线上容器、未触碰线上热钱包私钥或线上 SQLite）。

## 1. 结论

**跑通。** 使用桌面 `cch-wbtc-udt` 目录中的 cWBTC 发行方/持币钱包作为**外部出资钱包**（仅使用其私钥在内存中签名，未读取或打印私钥到上下文/日志，原文件未修改），通过 worktree 源码构建的 `faucet-ops replenish --asset cwbtc` 向线上专用 cWBTC 热钱包一笔直转 **2 枚各 100 cWBTC、各携带 200 CKB 容量**的 Pudge cWBTC 代币 cell。

交易已真实上链 `committed`（区块 `23521843`），核验时已达 **23 个确认**（远超 4 确认门槛）。公共 indexer 已收录两枚新 cell，逐枚经两个独立公共 RPC `get_live_cell` 确认为 `live`，lock 精确匹配线上 cWBTC 热钱包、type 精确匹配固定 Pudge cWBTC xUDT、16 字节小端 `data` 精确为 `100 cWBTC`（`10,000,000,000` base）、容量精确 `200 CKB`，且满足线上发送器 `PudgeCwbtcEngine::live_candidates` 的全部候选筛选条件。代币找零与普通 CKB 找零均只退回出资钱包自身 lock，代币守恒（零增发、零烧毁）与容量守恒精确成立。补货后线上 cWBTC 热钱包代币 cell 由 **3 枚 → 5 枚**、cWBTC 总量由 **39,800 → 40,000 cWBTC**（净增 **+200 cWBTC**），线上服务 `/healthz`、`/api/config` 与近期领取历史均正常。

## 2. 资产与钱包身份核实

### 2.1 `cch-wbtc-udt` 的资产正是水龙头使用的 Pudge cWBTC

- `faucet/src/pudge_cwbtc.rs` 钉死常量：
  - `CWBTC_CODE_HASH = 0x25c29dc317811a6f6f3985a7a9ebc4838bd388d19d0feeecf0bcd60f6c0975bb`
  - `CWBTC_ARGS = 0x9a1086531ed6dc69e0bd44cef5278e03faf3015b31aff60b08fb87663ce8507100000000`
- `~/Desktop/cch-wbtc-udt/issue-result.json`（公开链上发币记录，无私钥）中的 `typeScript` 与上述 `codeHash` / `hashType=type` / `args` **逐项完全一致**（decimals = 8）。
- `~/Desktop/cch-wbtc-udt/issuer.json` 公开字段 `lockHash = 0x9a1086531ed6dc69e0bd44cef5278e03faf3015b31aff60b08fb87663ce85071`、`lockScript.args = 0xee4f656e7099c2ce8a1ea97ece0cc83539443b6c`，故 `CWBTC_ARGS` 的前 32 字节正是该 `issuer.json` 地址的 lock hash。
- 该目录 `issuer.json` 字段为 camelCase `privateKey` + `address`，权限已是 `0600`（`-rw-------`）。由于 `faucet-ops` `load_secrets` 要求 snake_case `private_key` + `address`，本次在 `/tmp` 下用 `mktemp -d`（`0700`）新建独立目录，以 Python 读取原 JSON 后写出 `{"private_key": ..., "address": ...}` 临时文件并 `os.chmod 0600`：
  - **原 `~/Desktop/cch-wbtc-udt/issuer.json` 未做任何修改**；
  - 私钥值全程未打印到终端/日志/聊天上下文，未进入命令行参数、shell history 或 worktree；
  - `load_secrets` 校验了 `address` 与 `private_key` 推导 lock 一致后执行签名；任务完成后已用 `rm -P` 删除 `/tmp` 临时密钥文件并删除空目录。

### 2.2 参与地址与 lock

- **线上 cWBTC 热钱包**（目标 `--to` 与 `--protect-address`）：
  - 地址：`ckt1qyqtscf9rpxx9c3skqq4q2ev7pw03rdafwtqa69mru`（CKB2021 长地址 `ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsqdcvyj3snrzugctqq2s9vk0qh8c3k75h9sqs9kfd`）
  - lock：`code_hash=0x9bd7e06f3ecf4be0f2fcd2188b23f1b9fcc88e5d4b65a8637b17723bbda3cce8`，`hash_type=type`，`args=0xb86125184c62e230b001502b2cf05cf88dbd4b96`
  - 核实方式：`ckb-cli util address-info` 复核通过；并用线上近期已确认 cWBTC 领取（claim id=35 `0x585907fd04065d03f02eee2dc413fe535e00344ae3f6b993a8d351f900d5b24a`、claim id=34 `0xbdf1a19b9a55387061abb4a035351b726f654cacabcd8be92d877ffdcabfec2f`）的 `input[0]` prev_tx 输出 lock 交叉确认该 lock 仍是线上当前 cWBTC 发放钱包。
- **线上原生 CKB 热钱包**（仅作 `--protect-address` 保护，未向其打款）：
  - 地址：`ckt1qyqrxwqhtskwff7rnzum2qdkqxz7dgshc4dqn0qk6p`，lock args `0x3338175c2ce4a7c398b9b501b60185e6a217c55a`（由近期已确认 CKB claim id=37..42 的输入 lock 交叉确认）。
- **外部出资钱包（`cch-wbtc-udt` 发行方钱包，传 `--secrets`）**：
  - 长地址：`ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsq0wfajkuuyect8g584f0m8qejp489zrkmq2d6ls6`
  - 短地址（`.pending` 台账键）：`ckt1qyqwunm9decfnskw3g02jlkwpnyr2w2y8dkq7fwctz`
  - lock args：`0xee4f656e7099c2ce8a1ea97ece0cc83539443b6c`，与两个线上热钱包 lock 均不同。

## 3. 补前只读预检摘要

- 线上 GET（仅 GET）：
  - `/healthz` → HTTP 200 `{"status":"ok"}`
  - `/api/config` → HTTP 200 `{"assets":["ckb","cwbtc"],"mode":"pudge-real","network":"ckb_testnet",...}`
  - `/api/claims/history` → 近期 20 条记录全部 `confirmed`（无 `rejected` / `failed` 堆积）。
- 补前链高度（公共 indexer）：`indexer_tip = 23521819`。
- 出资钱包 indexer 全量扫描（`with_data=true`）：共 **2 枚** live cell，全部满足 `>=4` 确认：
  - 1 枚 Pudge cWBTC 代币 cell：`0x8062f10fe1ace15a9a65aa1e4b4834a707815edc995752ba8f1d951e87eb694d:0x1`，代币数量 `340282366920938463463340603287568211455` base，容量 `200` CKB，确认数 `119751`。
  - 1 枚普通 CKB cell（`type=null`、`data=0x`）：`0x8062f10fe1ace15a9a65aa1e4b4834a707815edc995752ba8f1d951e87eb694d:0x2`，容量 `5,799.99872028` CKB，确认数 `119751`。
  - `other_cell_count = 0`（无其他类型代币或非空 data 外来 cell）。
- 目标线上 cWBTC 热钱包补前库存（indexer 扫描）：
  - 代币 cell **3 枚**，合计 `3,980,000,000,000` base = **39,800 cWBTC**：
    - `39,600 cWBTC @ 146 CKB`（`0x585907fd…:0x1`）
    - `100 cWBTC @ ~200 CKB`（`0xf9fb6cb7…:0x0`）
    - `100 cWBTC @ ~200 CKB`（`0x245612d3…:0x0`）
  - 普通 CKB cell **1 枚**，容量 `4,999,653.99992390` CKB（充足）；`other_cell_count = 0`。

## 4. 执行过程与网络说明

### 4.1 公网 HTTPS 间歇性连接重置与 loopback 只读重试代理

本机直连公网节点 `https://testnet.ckb.dev` 与 `https://testnet.ckbapp.dev` 时，新 TLS 连接存在网络层间歇性重置（curl、Python `urllib`、Rust `reqwest` 均偶发 `TLS connect error` / `SSLEOFError` / `http error: error sending request`）。`faucet-ops` 单次 RPC 不自动重试，导致前两次 dry-run 分别在 `get_blockchain_info` / `get_block_hash` / `get_live_cell` 阶段提前报错退出（均发生在签名与落盘前，未生成 `<tag>.json`、未占用 `.pending`、未广播）。

为避免在 `--send` 阶段因网络抖动产生不确定结果，本次在 `127.0.0.1:63908` 启动了一个临时本地 JSON-RPC 转发代理：
- `/rpc` 转发到 `https://testnet.ckbapp.dev/`，`/indexer` 转发到 `https://testnet.ckbapp.dev/indexer`；
- 仅对**只读方法**（`get_blockchain_info`、`get_block_hash`、`get_live_cell`、`get_cells` 等）在传输层失败时做有限次数（最多 8 次、带退避）重试；**`send_transaction` 严格单次转发、不重试**；
- CLI 自身的 Pudge `chain == ckb_testnet` 与钉死创世哈希校验、签名、落盘、`.pending` 台账、flock 与返回 `tx_hash` 一致性校验全部照常执行；`status` 通过显式 `--rpc` / `--indexer` 指向同一代理查询。
- 补后独立核验改由 `curl`（带重试）直接请求 `https://testnet.ckb.dev`（RPC + indexer）与 `https://testnet.ckbapp.dev/` 两个独立公共节点完成。代理在任务核验结束后已停止。

### 4.2 补仓参数与 Dry-run（零副作用，exit 0）

最终选定参数：`--asset cwbtc --count 2 --token-amount 100 --cell-capacity 200 --max-fee-ckb 0.01`，并同时传入两个热钱包的 `--protect-address`。面额 `100 cWBTC @ 200 CKB` 与水龙头单笔发放标准面额/容量（`CWBTC_CLAIM_BASE`、`RECIPIENT_CAPACITY_SHANNONS`）一致。

经代理 dry-run 退出码 `0`，输出计划：
- 选币摘要：`索引器返回 2 枚；跳过未确认 0 / --db 占用 0 / .pending 认领 0 / 非目标资产或零代币 0；候选池 2 枚；最终选中 2 枚（代币 cell 1 枚 + 普通 CKB cell 1 枚）`。
- 来源签名钱包：`ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsq0wfajkuuyect8g584f0m8qejp489zrkmq2d6ls6`（外部出资钱包，非热钱包）。
- 目标地址：`ckt1qyqtscf9rpxx9c3skqq4q2ev7pw03rdafwtqa69mru`。
- 输入 2 枚：`8062f10f…:1`（200 CKB，代币 `…287568211455` base）与 `8062f10f…:2`（5,799.99872028 CKB，普通 CKB）。
- 输出 4 枚：
  - 输出 0：`200 CKB` + `100 cWBTC` → `destination`（线上 cWBTC 热钱包）
  - 输出 1：`200 CKB` + `100 cWBTC` → `destination`（线上 cWBTC 热钱包）
  - 输出 2：`146 CKB` + 代币找零 `340282366920938463463340603267568211455` base → `self`（出资钱包）
  - 输出 3：`5,453.99869323 CKB` 普通 CKB 找零 → `self`（出资钱包，≥61 CKB）
- 预计手续费 `2705 shannons (0.00002705 CKB)` ≤ `0.01 CKB`。
- dry-run 预演 `tx_hash = 0x9987747163958bc29337cfd6d8bbc5f8bb713e86c6ba91757bebc59487be8cd1`，且 dry-run 后确认未生成 `<tag>.json`。

### 4.3 正式发送（全任务仅执行一次 `--send`，exit 0）

与 dry-run 完全相同的参数原样追加 `--send`（未加 `--sender-paused-ack`、未加 `--db`、未使用任何热钱包私钥）：
- 原子落盘 `<tag>.json` 并在 `.pending/ckt1qyqwunm9decfnskw3g02jlkwpnyr2w2y8dkq7fwctz.json` 认领输入后广播成功，退出码 `0`。
- 广播返回哈希与本地 `tx_hash`（及 dry-run 预演哈希）完全一致：`0x9987747163958bc29337cfd6d8bbc5f8bb713e86c6ba91757bebc59487be8cd1`。

### 4.4 状态跟踪（`status --wait 600`，exit 0）

```
replenish-cwbtc-local-20261227-054249: Pending (tx 0x9987747163958bc29337cfd6d8bbc5f8bb713e86c6ba91757bebc59487be8cd1)
replenish-cwbtc-local-20261227-054249: Committed (tx 0x9987747163958bc29337cfd6d8bbc5f8bb713e86c6ba91757bebc59487be8cd1)
```

- 证据 JSON 中 `last_status = "Committed"`、`sent = true`、`asset = "cwbtc"`、`kind = "replenish"`。
- `.pending/ckt1qyqwunm9decfnskw3g02jlkwpnyr2w2y8dkq7fwctz.json` 已自动清回 `{}`（现场保留 `.pending` 与未跟踪 `.log` 文件在 worktree，不纳入 commit）。

## 5. 链上独立核验（公共 RPC / Indexer，curl 重试直连）

- `tx_hash`：`0x9987747163958bc29337cfd6d8bbc5f8bb713e86c6ba91757bebc59487be8cd1`
  - 从证据 `tx_hex` 按 molecule `Transaction` 偏移表切出 `raw` 序列化字节，以 `ckb-default-hash` 为 personalization 做 blake2b-256，重算哈希与 `tx_hash` **完全一致**。
- 节点状态：`https://testnet.ckb.dev` 与 `https://testnet.ckbapp.dev/` 两个独立公共 RPC 的 `get_transaction` 均返回 `tx_status.status = committed`，区块哈希一致。
- 所在区块：`tx_block = 23521843`（区块 hash `0xe27c68446cd2b01eb71e5654e9998234fb00aa2277451cd89fdef5715b835d1b`）。
- 确认深度：核验时 `indexer_tip_block = 23521865`，区块深度 `22`、确认数 `23`（同时满足发送器 `block_number + 4 <= indexer_tip` 条件）。

### 5.1 输入、输出 `get_live_cell` 与守恒核对

两枚输入 outpoint 的 `get_live_cell` 均返回 `cell = null`（已确认被本交易消耗）。

| 角色 | Outpoint (`tx_hash:index`) | 两个 RPC `get_live_cell` | 容量 (CKB) | 容量 (shannons) | 代币数量 (cWBTC / base) | type / data | lock 归属 |
|---|---|---|---:|---:|---|---|---|
| 目标输出 0 | `0x99877471…1e8cd1:0x0` | `live` / `live` | 200 | 20,000,000,000 | 100 / `10,000,000,000` | 固定 cWBTC xUDT / 16B LE | 线上 cWBTC 热钱包（`0xb861…4b96`） |
| 目标输出 1 | `0x99877471…1e8cd1:0x1` | `live` / `live` | 200 | 20,000,000,000 | 100 / `10,000,000,000` | 固定 cWBTC xUDT / 16B LE | 线上 cWBTC 热钱包（`0xb861…4b96`） |
| 代币找零 2 | `0x99877471…1e8cd1:0x2` | `live` / `live` | 146 | 14,600,000,000 | 找零 `…267568211455` base | 固定 cWBTC xUDT / 16B LE | 出资钱包自身（`0xee4f…3b6c`） |
| 普通找零 3 | `0x99877471…1e8cd1:0x3` | `live` / `live` | 5,453.99869323 | 545,399,869,323 | `null`（普通 CKB） | `type=null` / `data=0x` | 出资钱包自身（`0xee4f…3b6c`） |

- **代币守恒**：输入合计 `340282366920938463463340603287568211455` base = 输出代币合计 `340282366920938463463340603287568211455` base；`Σout - Σin = 0`，**零增发、零烧毁**（交易未动用 `xUDT` 发行增发权限，纯转账守恒）。
- **容量守恒与手续费**：输入容量 `599,999,872,028` shannons，输出容量 `599,999,869,323` shannons，差值 = 实际手续费 `2,705` shannons = `0.00002705 CKB`，与证据 `fee_shannons` 一致，远低于上限 `1,000,000` shannons（0.01 CKB）。
- **找零合规**：代币找零回出资钱包且容量 `146 CKB`（≥146），普通找零回出资钱包且容量 `5,453.99869323 CKB`（≥61）；目标热钱包**未收到任何找零**。

### 5.2 热钱包库存前后对比与线上发送器候选资格

- 线上 cWBTC 热钱包代币 cell 变化（indexer 全量分页 + 逐枚 `get_live_cell` 核验原 cell 是否仍 live）：
  - 补前：**3 枚**，总代币 **39,800 cWBTC**（`3,980,000,000,000` base）
  - 补后：**5 枚**（原 3 枚全部仍 `live`、未被线上发送器在窗口内花掉，净增 2 枚新 outpoint 已被公共 indexer 收录），总代币 **40,000 cWBTC**（`4,000,000,000,000` base）
  - 净变化：**+2 枚独立 cWBTC cell，+200 cWBTC**（精确等于目标输出总额 `20,000,000,000` base）
  - 补后热钱包普通 CKB cell 仍为 1 枚（容量 `4,999,653.99992390` CKB，未花热钱包 CKB，补资交易手续费由出资钱包承担）。
- **线上发送器可花性核对**：按 `faucet/src/pudge_cwbtc.rs` `live_candidates` 的条件（lock 匹配、固定 cWBTC `type`、16 字节 `data`、确认深度满足 `block_number + min_confirmations <= indexer_tip`、未被占用）逐条核对，两枚新 cell（`index=0x0`、`index=0x1`）均满足 `eligible_in_online_sender_live_candidates = true`。
- 补后线上服务健康检查（仅 GET）：
  - `GET /healthz` → `{"status":"ok"}`
  - `GET /api/config` → `mode=pudge-real`、`network=ckb_testnet`、`assets=["ckb","cwbtc"]`
  - `GET /api/claims/history` → 近期 20 条仍全部 `confirmed`

## 6. 边界与运维说明

1. **验证范围**：本次验证的是「外部持币钱包（`cch-wbtc-udt` 发币钱包）→ 线上 cWBTC 热钱包的 `--asset cwbtc` 免停服、免热钱包私钥、免 `--sender-paused-ack` 多输出代币补仓 → 上链确认满 4 确认 → 成为线上发送器可索引的合法候选代币 cell」全链路。**未向线上提交新的领取单**（避免人为制造测试领取流量），因此未额外验证「新补 cell 被线上发送器实际挑中发出」的出金闭环；但其候选筛选条件（type、16B data、lock、确认深度）与现有已被消耗的 100 cWBTC 代币 cell 完全同构。
2. **运维镜像版本**：`--asset cwbtc` 是在 `v0.1.8`（tag 指向 `c87e129`）之后通过 PR #32 合入 `main`（`0391320`）的，不在已发布的 `v0.1.8` GHCR 镜像里；因此本任务在实测走通后按仓库发布流程升版发布 `v0.1.9`（含服务镜像 `ghcr.io/retricsu/ckb-faucet:v0.1.9` 与运维镜像 `ghcr.io/retricsu/ckb-faucet-ops:v0.1.9`）。线上部署机是否升级运行镜像不在本次授权范围内，未执行线上容器更新。
3. **CLI 证据 `rpc` 字段**：因上述本机网络 TLS 抖动，`<tag>.json` 中 `rpc` 记录的是临时 loopback 转发代理地址（上游为 `https://testnet.ckbapp.dev/`）。代理已在核验完成后停止；后续如需用 `status`/`resend` 查询该 tag（交易已 `Committed`，无需 `resend`），显式传 `--rpc` 与 `--indexer` 公共端点即可覆盖（CLI 支持 `--rpc` 参数覆盖）。
4. **密钥安全**：全程未读取或展示私钥明文到上下文/日志；`/tmp` 下派生的 `0600` 临时密钥 JSON 已在核验后 `rm -P` 删除，`0700` 临时目录已删除；桌面 `cch-wbtc-udt/issuer.json` 原文件保持原样（`0600`）。已用 Python 对整个 worktree（含所有 evidence、源码、diff 涉及文件）扫描私钥 hex（带/不带 `0x`、大小写变体），确认**零命中**。

## 7. 证据清单（纳入 Git 提交）

目录 `evidence/replenish-cwbtc-live-20261227T054249Z/`：
- `precheck-and-before.json`：补前只读预检与线上 cWBTC 热钱包/出资钱包补前库存快照。
- `replenish-cwbtc-local-20261227-054249.json`：CLI 原子落盘的签名交易证据（`<tag>.json`）。
- `chain-verification.json`：补后独立链上核验（molecule raw 哈希重算、双 RPC committed、逐输入/输出 `get_live_cell`、代币与容量守恒、发送器候选条件、热钱包补前补后对比、线上服务补后 GET 健康检查）。

本地 worktree 中未跟踪保留的现场文件（未纳入 commit）：`dry-run.log`、`send.log`、`status-wait.log`、`.pending/`（已清为 `{}` 的台账与 0 字节 `.lock-*`）。
