# 双资产热钱包人工补仓值班 Runbook（CKB + cWBTC）

> **适用对象**：运维值班人员。目标是在队列因库存不足停滞时，用 5 分钟判读缺口、走对授权补仓流程，并确认恢复发放。
> **权威口径与边界**：选币算法、字段完整定义与首轮端到端演练见 [`inventory-and-manual-replenishment.md`](inventory-and-manual-replenishment.md)；容器启动样例见 [`../faucet/compose.yaml`](../faucet/compose.yaml) 与 [`verification-container-dual-asset.md`](verification-container-dual-asset.md)。本文只保留值班执行所需的命令、判读和停手路径，不重复展开设计推导。
> **安全红线**：服务守护进程**不做自动补仓**，`inventory_snapshot` 严格只读；仓库内的 `faucet-ops` 提供**人工授权后显式执行**的补资工具：`replenish`（外部出资钱包一笔多输出直转目标热钱包，默认 dry-run，只用外部出资钱包私钥签名，不碰线上热钱包私钥、不停发送器）与维护窗口内的 `split` / `sweep`。任何 `--send` 广播仍须先取得授权。私钥只存于 0600 受限文件，**绝不**粘贴到工单、聊天、终端回显或日志。本手册不假设值班人员拥有生产权限。

---

## 0. 值班速查清单（先看这一屏）

| 问题 | 判定与动作 |
| --- | --- |
| **什么时候补？** | 同时满足：① 对应资产 `queued_claims > 0`；② `max_fundable_queued_claims < batch_candidate_claims`（下一批凑不满，含 `= 0`）。`no_queued_claims`（无排队）时不补；若 `max_fundable_queued_claims = batch_candidate_claims < queued_claims`（如能发满 100 笔、第 101 笔起排队），报告会出现 `queued_backlog_exceeds_current_fundable_prefix_partial_batch_only`，属于正常下一批等待，无需立即补仓；只有连当前批上限都装不满且水位不足时才追加。 |
| **补哪个钱包、什么资产？** | **看钱包，不看申请资产名**：<br>① CKB 申请卡住 → 只往**原生 CKB 热钱包**补**普通 CKB**（首选 `faucet-ops replenish --asset ckb --to <CKB热钱包地址>`，见 §3.5）；<br>② cWBTC 代币不足 → 往**专用 cWBTC 热钱包**补 **Pudge cWBTC 代币 cell**（首选 `faucet-ops replenish --asset cwbtc --count N --token-amount T --cell-capacity C --to <专用cWBTC热钱包地址>` 外部持币钱包直转，授权后加 `--send`，见 §3.5；§3.2 仓库外手工工具为备选）；<br>③ cWBTC 容量/手续费不足 → 往**同一专用 cWBTC 热钱包**补**普通 CKB**（首选 `faucet-ops replenish --asset ckb --to <cWBTC热钱包地址>`，只补普通 CKB 即可，无需 cWBTC 热钱包私钥）。<br>两个热钱包 lock script 必须不同；`replenish` 要求**外部出资钱包**与目标热钱包 lock 不同（拒绝自转），严禁把热钱包自己的余额当作外部补资来源空转。 |
| **待谁确认？** | 值班运维盘点并出具《补仓方案单》 → **`<待填：补仓授权人/值班负责人>`** 审批 → **`<待填：资方/出金钱包负责人>`**（外部储备/运维出资钱包的负责人）核对出金来源与余额 → **`<待填：签名与广播执行人>`** 在受控环境执行（`replenish` 执行人只需持有**外部出资钱包** 0600 JSON，不需要热钱包私钥）。角色未定前一律视为未授权，只读停手。 |
| **什么时候算完成？** | ① 新补 outpoint 出现在盘点 `available_cells`（确认数 ≥ 门槛且索引已追平，不在 `unconfirmed_cells`）；② `max_fundable_queued_claims > 0`；③ 恢复发送器后，新批次输入与旧在途输入**零交集**，旧批次按原哈希推进不重发；④ 全部确认后再次盘点，`queued_claims=0`、在途清零、找零回到同一热钱包，脱敏记录归档。 |

**补前 10 秒自检**：以下任一命中，**先停手查第 4 节**，不要转账：
- `stop_reasons` 含 `database_is_local_mock_not_real_wallet_db`（连错 mock 库）；
- 两个钱包地址或 `lock_script_hash` 相同，或与运行实例的锁脚本不符（新旧地址字符串长短不同但解码后锁脚本相同不算不符）；
- `unconfirmed_cells > 0`（刚补的 cell 还没够确认数）；
- `all_wallet_inputs_occupied_by_in_flight_batches`（可用为 0 是因为全部押在在途批次，不是链上没钱）；
- 已有在途批次状态为 `not_found` / `unclear` / `rejected`（先对账，禁止用旧输入补仓或重发）。

---

## 1. 盘点命令与字段判读

### 1.1 对齐运行参数（避免算出来的可发笔数与发送器不一致）

盘点 CLI 默认值与 `compose.yaml` / `faucet/README.md` 默认值一致；若现网改过环境变量，盘点时必须显式传入相同值：

| 盘点 CLI 参数 | Compose / 环境变量 | 默认值 | 作用 |
| --- | --- | --- | --- |
| `--min-confirmations` | `FAUCET_PUDGE_CONFIRMATIONS` | `4` | 可用 cell 的最小确认数（确认数 = `indexer_tip_block - cell_block_number`） |
| `--sender-max-recipients` | `FAUCET_SENDER_MAX_RECIPIENTS` | `100` | 单批人数上限，决定 `batch_candidate_claims` |
| `--max-fee-ckb` | `FAUCET_PUDGE_MAX_FEE_CKB` | `0.01` | CKB 单批手续费硬上限 |
| `--cwbtc-max-fee-ckb` | `FAUCET_PUDGE_CWBTC_MAX_FEE_CKB` | `0.01` | cWBTC 单批手续费硬上限 |
| `--rpc` / `--indexer` | `FAUCET_PUDGE_RPC` / `FAUCET_PUDGE_INDEXER` | loopback `127.0.0.1:18114` | 节点与索引器地址；默认拒绝非回环地址 |

> **回环保护**：`inventory_snapshot` 默认只连 `127.0.0.1` / `localhost` / `[::1]`。对远程节点执行只读盘点需要 `--allow-non-loopback`，这属于显式授权动作，未经审批不要加。

### 1.2 宿主机 / 本地隔离盘点命令

在仓库根目录执行（使用已编译的二进制或 `cargo run --offline --locked --example inventory_snapshot --`）：

```sh
cd faucet
cargo run --offline --locked --example inventory_snapshot -- \
  --db /path/to/pudge-dual.db --asset all \
  --secrets /path/to/ckb-hot.json \
  --cwbtc-secrets /path/to/cwbtc-hot.json \
  --rpc http://127.0.0.1:18114 \
  --indexer http://127.0.0.1:18114
# 加 --json 输出机器可读报告；加 --asset ckb 或 cwbtc 只看单个钱包
```

- 密钥文件只用于在本地推导 lock script 和核对公开地址，**不会**打印私钥。
- 库不存在时直接报错退出，**不会**创建空库；不会跑迁移或写 `meta`。
- 盘点分步读取 SQLite → 索引器 → 节点 RPC，不是同一高度的原子快照。需要静态对账时，先暂停发送器（见下）。

### 1.3 Compose 部署的静态盘点路径

运行时镜像只包含 `faucet` 主程序，盘点 CLI 在运维机的仓库检出中运行。Compose 数据库在命名卷 `pudge-faucet-data`（可用 `FAUCET_VOLUME_NAME` 覆盖）中：

```sh
cd faucet
# 1) 暂停服务：防止组批竞争（进程随 SIGTERM 退出；若仍有未 checkpoint 的 WAL，会在下次打开库时恢复）
docker compose stop faucet

# 2) 拷出整个数据目录（含 pudge-dual.db 及可能存在的 -wal / -shm），避免漏读仍在 WAL 里的最近批次与在途占用
mkdir -p /tmp/pudge-dual-readonly
docker compose cp faucet:/var/lib/faucet/. /tmp/pudge-dual-readonly/

# 3) 使用宿主机 0600 密钥路径（即 .env 中 FAUCET_CKB_SECRET_FILE / FAUCET_CWBTC_SECRET_FILE）
#    连接经授权的节点/索引器执行只读盘点（远程端点须先获授权再加 --allow-non-loopback）
cargo run --offline --locked --example inventory_snapshot -- \
  --db /tmp/pudge-dual-readonly/pudge-dual.db --asset all \
  --secrets /absolute/path/to/ckb-hot.json \
  --cwbtc-secrets /absolute/path/to/cwbtc-hot.json \
  --rpc http://127.0.0.1:18114 --indexer http://127.0.0.1:18114

# 4) 完成授权补仓与补后盘点后，恢复发送器；恢复后先核对在途批次数与停服前一致
docker compose up -d --no-deps faucet
```

> 只读盘点本身不持有写事务，也可以在服务运行时直接对原库执行；但运行中读到的是相邻时刻组合，若刚广播/确认，间隔 1–2 个发送器轮询周期后再读一次确认稳定。

### 1.4 字段判读表（先看哪个数，再看什么含义）

| 报告字段 | 含义 | 值班动作 |
| --- | --- | --- |
| `wallet_address` / `lock_script_hash` | 由 0600 密钥文件推导出的热钱包公开地址与 lock hash | **按 `lock_script_hash` 与运行实例核对**（新旧镜像/工具版本混用时，`wallet_address` 可能是 `ckt1qy…` 旧短地址或 `ckt1qz…` 长地址，字符串不同但 `lock_script_hash` 相同即为同一钱包，滚动升级期间不要逐字符比对地址字符串）；两个资产的 `lock_script_hash` 必须不同 |
| `sender_mode` | 应为 `Some("pudge-ckb-real")`；若为 `Some("mock")` 或含 mock 库存会报 `database_is_local_mock_not_real_wallet_db` | mock 库立即停止，不得对真实钱包操作 |
| `indexer_tip_block` / `indexer_tip_hash` | 本次读取的索引器高度与区块哈希 | 记录进工单；两次盘点高度倒退说明发生重组或节点切换，停手 |
| `queued_claims` / `queued_amount_display` | 全量排队申请数与总金额 | CKB 的 `amount_base` 是**整数 CKB**（如 `10000`），cWBTC 是 8 位小数 base（`100 cWBTC = 10_000_000_000`） |
| `batch_candidate_claims` | 下一批实际参与选币的候选数（`min(queued_claims, max_recipients)`） | 评估单批缺口时用此数，不要直接用长队列总数 |
| `available_cells`（附 `plain_ckb` / `token` 计数） | **当前可分配输入**：已确认（≥门槛）、未被 `input_occupancies` 占用、经节点 `get_live_cell` 复核为 `live` 且脚本/数据合法 | 唯一可用于补缺口测算的库存 |
| `available_capacity_ckb` / `available_token_cwbtc` | 可用普通 CKB 与代币合计容量 / 可用 cWBTC 代币余额 | cWBTC 缺口必须**同时**看这两个值（见第 2 节） |
| `in_flight_batches` / `in_flight_cells` | `batched` / `broadcast` 且未拒绝批次的全部输入占用；含节点实时状态 `accepted` / `confirmed` / `not_found` / `rejected` / `unclear` | **权威防重用依据**：即使滞后索引仍返回这些 cell 为 live，也绝不计入可用 |
| `in_flight_capacity_unknown_cells` / `in_flight_output_capacity_shannons` / `in_flight_token_base` | 索引追平后从 `get_cells` 消失的在途输入数；从存库签名交易 `tx_hex` 解码出的输出总容量与代币守恒总量 | 在途金额 ≠ 0；总输入容量 = 输出总容量 + 手续费 |
| `rejected_occupied_*` | 终态拒绝批次保留的输入占用 | 保持占用，按第 4 节人工核查，禁止自动释放 |
| `unconfirmed_cells` | 索引器已返回、但确认数 `< min_confirmations` 的 cell | 等待确认并追平索引；**注意**：若此时可用 cell 全未确认，`available_cells` 为 0，报告也会连带出现 `all_wallet_inputs_occupied_by_in_flight_batches`，应优先看 `unconfirmed_cells` |
| `lagged_spent_cells` | 索引滞后仍返回、但 SQLite 已确认/拒绝批次花掉的 cell | 正常现象，绝不重选 |
| `skipped_cells` | 非预期 type script 或畸形 data（如 cWBTC 钱包里的异形 xUDT cell） | 不计入库存，人工核查来源，不当作可用代币 |
| `max_fundable_queued_claims` | 复用发送器纯选币函数算出的**下一批最多可支付申请数** | 补仓是否到位的核心指标 |
| `stop_reasons` | 停止/提示原因列表 | 对照第 2、4 节执行 |

**单位速记**：`1 CKB = 100,000,000 shannons`；`1 cWBTC = 100,000,000 base`；每笔 cWBTC 申请固定 `100 cWBTC + 200 CKB` 输出容量；CKB 申请面额为 `10,000 / 100,000 / 300,000` 整数 CKB。

---

## 2. 三个缺口与保持独立输入原则

### 2.1 三个缺口的区别（补错钱包或资产不会解锁队列）

| 缺口 | 发生钱包 | 盘点特征（合成演练实测） | `stop_reasons` 关键项 | 正确补仓动作 |
| --- | --- | --- | --- | --- |
| **A. 原生 CKB 不足** | 原生 CKB 热钱包 | 排队 1 笔（10,000 CKB）：可用 cell = 0 → `no_available_ckb_cells_replenish_same_wallet`；或仅有 1 枚 5,000 CKB cell → `insufficient_ckb_for_outputs_min_change_and_fee`，`max_fundable=0` | `no_available_ckb_cells_replenish_same_wallet` 或 `insufficient_ckb_for_outputs_min_change_and_fee` | 只往**原生 CKB 热钱包**补**普通 CKB**（无 type script、空 data）。单枚 cell 建议 `≥ 目标收款额 + 61 CKB + 费用余量`（如 10,000 CKB 面额批次补 20,000 CKB） |
| **B. cWBTC 代币不足** | 专用 cWBTC 热钱包 | 可用普通 CKB 充足（如 2,000 CKB），但 `available_token_cwbtc = 0`（或 `< 100`），`max_fundable=0` | `insufficient_cwbtc_token_balance_replenish_token` | 往**专用 cWBTC 热钱包**补固定 Pudge cWBTC 代币 cell（首选 `faucet-ops replenish --asset cwbtc --count N --token-amount T --cell-capacity C --to <cWBTC热钱包ckt1地址>`，如 `--count 1 --token-amount 100 --cell-capacity 200` 补 1 枚 `100 cWBTC @ 200 CKB`，外部持币钱包直转；**只补普通 CKB 无法解决**） |
| **C. cWBTC 钱包普通 CKB 容量/手续费不足** | 专用 cWBTC 热钱包 | 代币够（如 `100 cWBTC`），但全部可用容量只有 `200 CKB`（代币 cell 自带容量），`max_fundable=0` | `insufficient_ckb_capacity_for_recipients_token_change_plain_change_and_fee` | 往**同一专用 cWBTC 热钱包**补**普通 CKB**（首选 `faucet-ops replenish --asset ckb --to <cWBTC热钱包ckt1地址> --outputs ...`，如 +2,000 CKB；或补高容量代币 cell）；**只补 CKB 热钱包无效** |

**cWBTC 单批保守容量预检公式**（与发送器 `select_cwbtc_prefix` 一致，盘点直接复用）：

```text
可用代币输入自带容量 + 可用普通 CKB 容量
  ≥ N × 200 CKB（收款输出）+ 146 CKB（代币找零最小占用）+ 61 CKB（普通找零最小占用）+ 2,000 shannons（费用余量）
```

- 代币余额需 `≥ N × 100 cWBTC`；只接受固定 Pudge cWBTC type script（`code_hash=0x25c29dc3…0975bb`、`hash_type=type`、36 字节 args `0x9a108653…00000000`，data 恰为 16 字节小端）。
- 实际构造时 SDK `check_balance` 还会按 128 KiB 体积内部预留约 `0.00131 CKB`；处于临界容量时发送器返回 `Ok(None)` 整批保持 `queued`，**不会**部分落库或产生半截交易。
- 最终手续费 = `max(体积, cycles×0.0001705714)×1000 shannons/KW + 1000 shannons 余量`，且不得超过 `--cwbtc-max-fee-ckb`（默认 `0.01 CKB = 1,000,000 shannons`）。原生 CKB 找零必须 `≥ 61 CKB`，否则宁可减少本批收款人数。

### 2.2 保持独立输入的 4 条原则

1. **按 outpoint 隔离，不按余额隔离**：`input_occupancies` 对 `batched` / `broadcast`（且 `rejected_at IS NULL`）批次的每个输入 `tx_hash:index` 持续占用。只要发送器未确认，绝不从滞后索引或节点 `live` 结果中重选这些 outpoint。
2. **两个热钱包物理隔离**：`--pudge-secrets`（原生 CKB）与 `--pudge-cwbtc-secrets`（cWBTC）推导出的 lock 必须不同；启动与盘点都会拒绝同钱包配置。
3. **找零与补容量留在同一钱包**：cWBTC 交易的代币找零（`≥146 CKB`）和普通 CKB 找零（`≥61 CKB`）必须回到该笔输入所属的专用 cWBTC 热钱包；原生 CKB 找零回到原生 CKB 热钱包。
4. **外部补资用新 outpoint**：从热钱包以外的资金源转入（首选 `replenish`：出资 lock 与热钱包 lock 不同，输入与线上发送器 100% 不相交），或在热钱包内只用**已确认且未占用**的自有 cell 做拆分/合并；严禁用另一批在途交易的未确认找零或未确认输入补仓。

---

## 3. 人工补仓执行步骤

> **两条路径分工**：
> - **普通 CKB 补仓 / 预拆备货（缺口 A 与缺口 C，日常首选）**：走 **§3.5 `faucet-ops replenish --asset ckb`** —— 外部出资钱包直转 N 枚独立面额普通 CKB cell 到目标热钱包，**无需暂停发送器、无需维护窗口、无需热钱包私钥、无需 `--sender-paused-ack`**。日常「预拆备货」与「补仓」合并为同一个动作，热钱包原地 `split`（需维护窗口）与 #25 的运行时动态暂停降为兜底场景。
> - **cWBTC 代币 cell 补仓（缺口 B，首选）**：走 **§3.5 `faucet-ops replenish --asset cwbtc --count N --token-amount T --cell-capacity C`** —— 由持有 cWBTC 的**外部出资钱包**把 N 枚固定面额的 Pudge cWBTC 代币 cell（指定 `--cell-capacity` CKB 容量，≥146 CKB）直接补到专用 cWBTC 热钱包，代币找零与普通 CKB 找零都只回出资钱包自身；同样**不需要热钱包私钥、不需要停发送器、不需要 `--sender-paused-ack`**，默认 dry-run，取得单独明确授权后加 `--send`。签名与广播均须取得授权。
> - **仓库外手工工具备选与热钱包原地 `split`/`sweep`（兜底）**：当外部持币方不用 `replenish --asset cwbtc` 而改用其自有钱包/受控签名工具转 cWBTC 代币 cell 时走 §3.1 → §3.2；热钱包原地 `split`/`sweep` 遵循 [`faucet-ops-cli.md`](faucet-ops-cli.md) 的维护窗口流程。所有广播均须取得**后续单独明确授权**。

### 3.1 补前核对（地址、网络、缺口）

- [ ] **网络门禁**：节点 `get_blockchain_info.chain == "ckb_testnet"`，创世哈希为 `0x10639e0895502b5688a6be8cf69460d76541bfa4821629d86d62ba0aae3f9606`（盘点工具会自动校验，不匹配直接报错）。
- [ ] **地址核对**：收款地址必须是 Pudge 测试网 `ckt1…`（主网 `ckb1…` 会被拒绝）。用对应 0600 密钥文件推导地址/锁脚本，与运行实例启动日志（发送器开启时的 `ckb_wallet`/`cwbtc_wallet`/`wallet` 字段）、`/api/config` 返回的 `mode`（`pudge-real`）及盘点输出 `wallet_address` / `lock_script_hash` 核对（**以锁脚本/`lock_script_hash` 一致为准**：旧短地址 `ckt1qy…` 与长地址 `ckt1qz…` 是同一钱包；`/api/config` 只返回 `mode`/`network`/`assets`/`explorer`，不含热钱包地址；`--no-sender` 只接单模式启动日志也不打印热钱包地址，此时用 0600 密钥推导（`faucet-ops cells`）与 `inventory_snapshot` 的 `lock_script_hash` 互核，详见 §5.3）。
- [ ] **双钱包区分**：确认 CKB 与 cWBTC 地址不同，本次要补的是哪一个（对照第 2.1 节表格）。
- [ ] **在途对账**：记录补前快照：可用 outpoint 列表、`in_flight_batches` 的 `tx_hash` 与节点状态、`unconfirmed_cells`、`skipped_cells`。`replenish` 路径**无需暂停发送器**，直接只读执行 `inventory_snapshot` 即可（服务运行中读到的是相邻时刻快照，但外部出资 lock 与热钱包输入不相交，不影响补资安全性）；仅维护窗口内的原地 `split`/`sweep` 需要暂停排空。
- [ ] **编制《补仓方案单》**（示例数字均为演练值，非生产建议）：
  - 目标钱包地址、资产类型（普通 CKB / Pudge cWBTC xUDT）、金额与 cell 容量（如 CKB `4 × 30,062 CKB`，或 cWBTC `100 cWBTC @ 200 CKB` + 普通 CKB `2,000 CKB`）；
  - 出资来源钱包地址与输入来源（`replenish --asset ckb` 自动从出资钱包选未确认数不足/非普通 CKB/`.pending`/`--db` 占用之外的普通 CKB cell；`replenish --asset cwbtc` 额外选取出资钱包中合法的固定 Pudge cWBTC 代币 cell 与普通 CKB cell，CLI 对选中输入逐枚 `get_live_cell` 复核）、预估手续费（硬上限 `0.01 CKB`）、找零去向（`replenish` 一律回**出资钱包自身**——`--asset ckb` 为 ≥61 CKB 普通 CKB 找零；`--asset cwbtc` 为 ≥146 CKB 的代币找零（仅当输入代币 > 目标代币时）+ ≥61 CKB 的普通 CKB 找零，均不留粉尘；热钱包内 `split` 回热钱包）。

### 3.2 授权签名与广播（仓库外受控手工工具备选路径：cWBTC 代币 cell 外部转账）

> 缺口 B 的日常首选是 §3.5 `faucet-ops replenish --asset cwbtc`（由外部持币钱包一条 CLI 直转指定面额与容量的 cWBTC 代币 cell，自带参数互斥、守恒与台账闭环）。本节保留给**不使用 `replenish --asset cwbtc`、而由外部持币方用仓库外受控钱包工具手工转代币 cell** 的备选场景。若用 `faucet-ops split`/`sweep` 做热钱包内操作，遵循 [`faucet-ops-cli.md`](faucet-ops-cli.md) 的维护窗口与 `--sender-paused-ack` 要求。

1. 值班运维将《补仓方案单》提交 **`<待填：补仓授权人>`** 与 **`<待填：资方/出金负责人>`** 审批。
2. 授权签名执行人使用受控钱包工具构造交易并复核：
   - 原生 CKB 输出（如随代币 cell 一并补容量或单独补普通 CKB）：`type = null`，`data = 0x`；
   - cWBTC 输出：固定 Pudge xUDT type script，16 字节小端金额；代币输入总量 = 目标代币输出 + 代币找零；
   - cell deps 包含已验证的 sighash dep 与 cWBTC code dep（`0xbf6fb538…f5f#0`）；
   - 变更/找零回**出资钱包自身**地址（而非目标热钱包，避免给热钱包引入非预期大 cell），手续费 ≤ 上限。
3. 签名并在 Pudge 测试网广播，记录 `tx_hash` 与输出的 `outpoint`。**不得**修改本仓库数据库或在数据库里手工伪造批次记录（外部补资不经过 `batches` 表）。

### 3.3 等待链上确认与索引追平

1. 用节点/浏览器查询补资 `tx_hash`，等待达到运行门槛（默认 `FAUCET_PUDGE_CONFIRMATIONS=4`，即至少 4 个确认）。
2. 确认索引器 `get_indexer_tip` 的 `block_number` 已越过补资交易所在区块（`tip - tx_block ≥ min_confirmations`）。
3. 若盘点显示 `unconfirmed_cells > 0`，继续等待，**不要**为了提前恢复而调低 `--min-confirmations`。

### 3.4 补后再盘点与恢复发送

1. 再次运行 `inventory_snapshot`（若之前停了容器/进程，先保持暂停状态完成静态补后盘点）：
   - 新补 outpoint 出现在 `available_cells`，而非 `unconfirmed_cells` 或 `skipped_cells`；
   - 可用容量 / 代币余额达到方案预期，`max_fundable_queued_claims` 恢复 `> 0`；
   - 原有 `in_flight_batches` 占用保持不变。
2. 恢复发送器：`docker compose up -d --no-deps faucet`（宿主机进程则按原启动参数重新拉起）。
3. 观察恢复发放：
   - 新批次的输入与补前在途批次输入**两两不交**；
   - 旧在途批次按原 `tx_hash` 推进，字节与哈希不变，不重复广播；
   - 新批次确认后再次盘点：`queued_claims=0`（或剩余排队仅因下一批库存仍不足）、在途占用清零、找零回到同一热钱包。
4. 将补前/补后盘点 JSON、授权单号、补资 `tx_hash` 与恢复后批次 `tx_hash` 写入工单归档（脱敏模板见第 4.2 节）。

> **适用范围说明**：§3.4 第 2 步「恢复发送器」以及 §1.3/§3.1 中的暂停容器步骤仅针对暂停过发送器的路径（维护窗口内 `split`/`sweep` 或静态拷库盘点）。走 §3.5 `replenish` 时**发送器从未停止**，跳过恢复容器步骤，直接观察新补 cell 满 4 确认进入 `available_cells`、队列自动消化即可。

### 3.5 日常首选：`faucet-ops replenish` 外部出资一笔多输出直转

**原理**：外部储备/运维/持币出资钱包用**一笔交易**直接向目标热钱包 lock 转出 N 枚指定面额的 cell（`--asset ckb` 为普通 CKB cell，`--asset cwbtc` 为固定 Pudge cWBTC 代币 cell），另向**出资钱包自身**退回找零（手续费只从最后一枚普通 CKB 找零扣）。完全不用热钱包私钥，也不与线上发送器争输入。

适用目标钱包（`--to` 都传公开 `ckt1...` 地址字符串即可，不挂载热钱包密钥）：
- **缺口 A（原生 CKB 不足）**：`--to` 填**原生 CKB 热钱包**地址，`--asset ckb`；
- **缺口 C（cWBTC 热钱包普通 CKB 容量/手续费不足）**：`--to` 填**专用 cWBTC 热钱包**地址（`--asset` 仍为 `ckb`，因为补的是普通 CKB cell）；
- **缺口 B（cWBTC 代币不足）**：`--to` 填**专用 cWBTC 热钱包**地址，`--asset cwbtc`，并用 `--count N --token-amount T --cell-capacity C` 指定枚数、每枚代币数量（单位 **cWBTC**）与每枚 cell 的 CKB 容量（单位 **CKB**，≥146）。

> **单位红线（切勿把 CKB 当成 cWBTC）**：`--token-amount` 是**代币数量，单位 cWBTC**（如 `100` = 100 cWBTC = `10,000,000,000` base，最多 8 位小数且 `>0`）；`--cell-capacity` 是**该枚代币 cell 携带的 CKB 容量，单位 CKB**（如 `200` = 200 CKB 容量，必须 `≥146` CKB 且满足目标锁脚本实际占用）。`--asset cwbtc` 下禁用 `--outputs`/`--amount`（它们是 `--asset ckb` 的 CKB 面额参数），`--asset ckb` 下也禁用 `--token-amount`/`--cell-capacity`。
>
> **大额/多批容量与确认自检（2026-12-27 实测补充）**：`N × cell-capacity` 的 CKB 容量要由**出资钱包**承担（热钱包只进不出）。若出资钱包刚输出过一笔、主要靠上笔找零继续补，先确认它的普通 CKB 足以覆盖目标容量缺口 + 找零下限（≥61 CKB 普通 + 按情况 ≥146 CKB 代币）+ 手续费；不够时 dry-run 会报「普通 CKB 容量不足」，可调小 `--count`、保持 UDT 总额调大 `--token-amount`（参考实测 `--count 10 --token-amount 10000 --cell-capacity 200` = 10 万 cWBTC 只需 2,000 CKB 目标容量），或先向出资钱包补普通 CKB。多批连续补资时，**上一批找零需满 4 确认**才会被下一笔选中。详见 [`faucet-ops-cli.md`](faucet-ops-cli.md)「大额 / 多批补仓与容量自检」。

**执行步骤**（可在独立运维机或部署机上执行；密钥文件权限必须 `0600`）：

1. **准备与审批**：按 §3.1 完成只读盘点与《补仓方案单》，取得 §0「待谁确认」链条审批；确认外部出资钱包（`--secrets`）lock 与目标热钱包 lock 不同（CLI 强制拒绝自转，也强制拒绝出资 lock 命中受保护热钱包 lock——容器内自动保护 `/run/secrets/ckb-hot.json`、`/run/secrets/cwbtc-hot.json` 及 `FAUCET_PUDGE_SECRETS`/`FAUCET_PUDGE_CWBTC_SECRETS` 指向的已存在密钥文件；在外部运维机上建议显式加 `--protect-address <CKB热钱包地址> --protect-address <cWBTC热钱包地址>`）。严禁用一把线上热钱包去给另一把热钱包免停服补仓。
2. **Dry-run（默认，零副作用）**：不传 `--send`、不加 `--sender-paused-ack`：

   ```sh
   # 方式一：显式多面额（面额单位 CKB，单枚 ≥61 CKB，数量 N ≥ 1）
   faucet-ops replenish \
     --secrets /path/to/source-funding-wallet.json \
     --to ckt1qz...目标热钱包地址... \
     --asset ckb \
     --outputs 30062,30062,30062,30062 \
     --tag replenish-YYYYMMDD-01 \
     --rpc https://testnet.ckb.dev --indexer https://testnet.ckb.dev/indexer

   # 方式二：糖参数（与 --outputs 互斥；--count 需 1..=1000 且与 --amount 成对）
   faucet-ops replenish \
     --secrets /path/to/source-funding-wallet.json \
     --to ckt1qz...目标热钱包地址... \
     --asset ckb --count 4 --amount 30062 \
     --tag replenish-YYYYMMDD-01 \
     --rpc https://testnet.ckb.dev --indexer https://testnet.ckb.dev/indexer

   # 方式三（缺口 B：补 cWBTC 代币）：外部持 cWBTC 钱包补 10 枚「100 cWBTC @ 200 CKB」代币 cell
   # --token-amount 单位 cWBTC（代币数量），--cell-capacity 单位 CKB（cell 容量，≥146 CKB）
   faucet-ops replenish \
     --secrets /path/to/external-cwbtc-holder-wallet.json \
     --to ckt1qz...专用cWBTC热钱包地址... \
     --asset cwbtc --count 10 --token-amount 100 --cell-capacity 200 \
     --tag replenish-cwbtc-YYYYMMDD-01 \
     --protect-address <CKB热钱包地址> --protect-address <cWBTC热钱包地址> \
     --rpc https://testnet.ckb.dev --indexer https://testnet.ckb.dev/indexer
   ```

   核对输出中的：来源签名钱包地址 == 审批的**外部出资钱包**（不是热钱包！）、目标地址 == 审批的目标热钱包、恰好 N 枚 `-> destination` 输出（`--asset ckb` 为指定 CKB 面额普通 cell；`--asset cwbtc` 为指定 cWBTC 面额、指定 CKB 容量的 Pudge 代币 cell）以及找零明细（`--asset ckb`：1 枚 `-> self` 普通找零 `≥61 CKB`；`--asset cwbtc`：按需 1 枚 `-> self` 代币找零 `>=146 CKB` 且代币余额符合预期 + 1 枚 `-> self` 普通 CKB 找零 `≥61 CKB`，目标热钱包绝不收找零）、代币与容量守恒摘要、手续费 `<= --max-fee-ckb`（默认 `0.01` CKB）和选币跳过摘要。dry-run 不签名、不写 `<tag>.json`、不占 `.pending`、不广播（失败非零退出）。
3. **发送（加 `--send`，不加 `--sender-paused-ack`）**：把上面命令原样加 `--send` 执行。CLI 只用 `--secrets` 出资钱包私钥签名；先把签名交易原子防覆盖写入 `<tag>.json` 并在 `.pending/`（按**出资钱包**键）认领输入，再广播并核对节点返回哈希与本地一致。
   - **不要**在另一台机器或另一个空 `--evidence-dir` 对同一出资钱包换 tag 重跑同一批补资（跨实例无法共享 `.pending` 台账，链上未确认前重签有双花尝试风险）。
4. **跟踪确认（无需重启/恢复任何容器）**：

   ```sh
   faucet-ops status --tag replenish-YYYYMMDD-01 --wait 600 \
     --evidence-dir /path/to/shared-evidence
   ```

   - `status` 使用证据文件里保存的 `rpc` 地址查询并做 Pudge 网络门禁（无需重传 `--rpc`）。退出码：`0` = `Committed`（自动清除该 tag 的 `.pending` 占用）；`3` = 尚未确认/超时（保留占用）；`4` = 节点报 `Rejected`（保留占用，人工核查）。
5. **异常处置闭环（`replenish` 的常规重播不需要 `--sender-paused-ack`，且须证据与 `.pending` 台账 `kind` 均为 `replenish`；例外：若重播时来源 lock 命中本机当前挂载/环境配置的受保护热钱包，或台账 `kind` 非 `replenish`，`resend` 会拒绝免 ack 重播，需人工核查后带 `--sender-paused-ack` 或按规则处理）**：
   - **已完成 `.pending` 认领后进程被 kill / 崩溃 / 响应不明**：`<tag>.json` 与 `.pending` 认领已在广播前持久化（flock 由内核随进程退出自动释放，不会卡死台账）。重启后先 `faucet-ops status --tag TAG` 查链：已上链则按正常跟踪；查不到（`Unknown`）或响应不明时执行 `faucet-ops resend --tag TAG` 重播**同一份存盘签名字节**（`tx_hex` 逐字节一致，绝不重建交易、绝不改哈希；`resend` 同时核对本地 raw 哈希与证据哈希、台账每一项 `tag`/`tx_hash`/`kind` 一致）。
   - **落盘后、认领完成前中断，或认领时输入已被其他 tag 抢占**：`<tag>.json` 已存在但 `.pending` **没有该 tag 的认领**（或只有部分同 tag 条目但输入不全在台账）。此时 `status` 显示 `Unknown`（退出码 3），`resend` 会**拒绝重播**：台账完全无此输入时报 `不在待定台账…`，输入已被其他 tag 认领时报 `现属 tag … 与证据 tag … 不符`。这是正确的防双花保护：先用链上 `get_transaction` 核对 `tx_hash` 未被节点接收，查看 `.pending` 台账确认这些输入实际被哪个 tag 占用（不要 `release` 他人的占用 tag），确认未上链后用**新 tag** 重新 dry-run 发起；旧 `<tag>.json` 留档不覆盖。同理，`release` 过的 tag 或被人为篡改过台账 `kind`/`tag` 的证据，`resend` 同样拒绝无保护重播。
   - **广播返回明确错误/长期未入池且人工确认已废弃**：核对链上 `get_live_cell` 确认输入未被该笔消耗后，执行 `faucet-ops release --tag TAG --confirm` 释放 `.pending` 占用（释放后该 tag 的 `resend` 会被拒绝；确认仍要补资需换**新 tag** 重新 dry-run/审批）。
6. **补后核对（§3.3 / §3.4 的口径，但不停服）**：
   - `faucet-ops cells --secrets /path/to/target-check.json`（若手上有目标热钱包只读密钥文件）或 `inventory_snapshot`：确认新增恰好 N 枚对应面额/容量的 cell（`--asset ckb` 为普通 CKB cell；`--asset cwbtc` 为固定 Pudge cWBTC 代币 cell，可用 `cells --asset cwbtc` 核对 `kind=cWBTC`、面额与容量）；确认数 `<4` 时在 `unconfirmed_cells`，满 4 确认且索引追平后进入 `available_cells`。找零（代币找零与普通找零）只在**出资钱包**出现。
   - 若在外部独立运维机执行（不挂载线上 SQLite，无法跑 `inventory_snapshot`），可用**公共 indexer 按热钱包 lock 扫描 + 逐枚 `get_live_cell` 核对**新 outpoint `live`、lock/type/16B LE `data`/容量精确且确认数达标（满足发送器 `live_candidates` 筛选条件），并用 `ckb-cli` 或公开 lock 推导比对目标地址；回到部署机后建议再用 `inventory_snapshot` 交叉确认线上库口径的 `available_cells`（见附录 B 真实链演练记录）。
   - 确认 `max_fundable_queued_claims` 恢复（有排队时 `>0` 且队列逐步消化）、发送器在途批次与补资输入零交集。
   - 把 `<tag>.json`（含 `tx_hash`、`tx_hex`、输入输出、`fee_shannons`）与补后 `inventory_snapshot --json` 摘要归档进工单。

### 3.6 告警阈值与水位建议（基于现有实测的初版口径）

区分两类阈值——**触发补仓的动作阈值**与**提前预警的人工核查阈值**：

1. **动作阈值（立即走 §0 审批补仓）**：`queued_claims > 0` 且 `max_fundable_queued_claims < batch_candidate_claims`。该口径已在 loopback 演练（附录 A S2/S3）与 `inventory_snapshot` 中一致实现，无新增主观参数。
2. **提前预警阈值（触发值班人工核查与备货，不等于盲目自动打钱）**：为什么要在「还没断发」时预警——外部补资到热钱包后必须满 `FAUCET_PUDGE_CONFIRMATIONS`（默认 **4 确认**）才会进入 `available_cells`（§1.4 `unconfirmed_cells` 规则），不能拿未确认 cell 提前顶数。仓库实测参考值：
   - 公开 Pudge 小样本「广播 → 1 区块 `committed`」耗时 **24–52 秒**，普通 RPC 读延迟 p50 **1.1–2.2 秒**（[`pudge-concurrency-throughput-benchmark.md`](pudge-concurrency-throughput-benchmark.md) §2）；满 4 确认还需在此基础上再等待后续区块，叠加人工审批时间，建议按**至少提前 10 分钟响应缓冲**安排值班盯盘（10 分钟为运维响应 SLA 建议值，非链上实测）。
   - 实测批次手续费：原生 CKB 2 收款批次 **1,569 shannons**（[`pudge-native-ckb-batch-verification.md`](pudge-native-ckb-batch-verification.md)）、loopback 演练 CKB/cWBTC 批次 **1,512 / 1,877 shannons**（附录 A S7），均远低于单笔默认上限 `0.01 CKB`（1,000,000 shannons）。
3. **初始水位建议值**（下面标注「建议」的数值为可调初值，需上线后按真实队列到达率与批次实际输入消耗 `used` 统计校准，**不是**压测外推的生产定论）：
   - **原生 CKB 热钱包**：同时看可用普通 CKB cell 枚数（`plain_ckb` / `available_cells`）与 `available_capacity_ckb`，不能只看 CKB 总额（1 枚大 cell 只能占一个输入位，每批发货找零又需重新等 4 确认）。建议初始预警线：`plain_ckb` 可用枚数 **`< 20` 枚**，**或** `available_capacity_ckb` 不足以支付「2 个目标批次的收款总额 + 找零与费用余量」。补货面额沿用 §2.1 缺口 A 建议（例如 10,000 CKB 档需求补 `20,000` 或 `30,062 CKB` 独立 cell；`30,062` 这类整数面额与 `replenish --outputs` 配合可直接备货 N 枚）。
   - **cWBTC 热钱包**：同时看 `available_token_cwbtc` 与普通 CKB 容量（两者短板决定可发笔数）：
     - 代币预警线（建议按 2 个满批 `M = FAUCET_SENDER_MAX_RECIPIENTS`（默认 100）缓冲）：`available_token_cwbtc < 2 × M × 100 cWBTC`（默认参数下即 `< 20,000 cWBTC`）。
     - 普通 CKB 容量预警线：按 §2.1 保守预检公式代入 `N = 2 × M`（默认 `N = 200`）计算（约 `200×200 + 146 + 61 ≈ 40,207 CKB` 加余量，具体以 §2.1 公式为准），或可用容量不足以再发 `2 × M` 笔。
4. **硬门禁不要告警替代**：`stop_reasons` 命中 §0「补前 10 秒自检」任一停手项时，告警动作是**停手与升级核查**，不是「多补点钱试试」。

### 3.7 可选演练：用 QuotaCell 补充原生 CKB

按 [Issue #37](https://github.com/ckb-devrel/ckb-faucet/issues/37)，迁移完成后可在 Pudge 用一次性钱包评估 QuotaCell。日常补仓和多枚独立 cell 备货仍以 §3.5 的 `faucet-ops replenish` 为首选。演练已验证原生 CKB 的补仓、盘点和发放。QuotaCell 未经审计，cWBTC 兼容性与代币 cell 容量处理尚未验证，cWBTC 缺口继续按 §2.1 与 §3.5 处理。

1. **补前核对与审批**：按 §3.1 核对 `ckb_testnet` 与目标原生 CKB 热钱包 lock，记录补前盘点。由 Pocket 所有者设置累计限额、单笔限额及固定收款 lock，受限补仓密钥可在限额内向该 lock 补仓。复核策略代码 outpoint 仍为 `live` 且数据哈希匹配。外部出资只选无 type、空 data 的普通 CKB cell，并排除部署依赖 outpoint；部署保管钱包与日常出资钱包分开。广播按 §0 取得授权。
2. **选择补仓方式**：QuotaCell 每次补仓更新 Pocket 状态，并在目标 lock 下生成一枚普通 CKB cell。后续补仓依赖更新后的 Pocket 状态。需要一笔备好多枚独立输入时，走 `faucet-ops replenish --asset ckb --outputs …`。若要在热钱包原地拆分，按 [运维 CLI](faucet-ops-cli.md) 的维护窗口流程暂停发送器并使用 `--sender-paused-ack`。
3. **补后核对**：记录补仓 `tx_hash`、目标 outpoint 和容量；回执不明时先按原哈希查链，再决定后续动作。按 §3.3 等待索引追平及达到运行门槛（默认四块深度），用 `inventory_snapshot` 核对该 outpoint 进入 `available_cells`，并在有排队时检查 `max_fundable_queued_claims`。按 §3.4 核对后续批次与补前在途输入零交集，归档批次哈希和补后盘点。

---

## 4. 异常停手与记录路径

### 4.1 四类异常的停手条件与处置

| 异常场景 | 触发信号 | 立即停手动作 | 记录与升级路径 |
| --- | --- | --- | --- |
| **确认不一致**（节点 / 索引器 / 库状态矛盾） | ① 盘点报错 `all N candidate wallet cells failed get_live_cell verification`；② 库内 `broadcast`，节点却报 `rejected` 或 `not_found`；③ 同一笔申请出现多个不同交易哈希，或节点报 `rejected` 后批次进入终态拒绝 | 保持发送器暂停；**禁止**删除 `input_occupancies`、禁止手工改批次状态、禁止用原输入另发新交易 | 记录报错原文、`tx_hash`、`indexer_tip_block`、各节点 `get_transaction` / `get_live_cell` 结果；终态拒绝占用按 [`../faucet/README.md`](../faucet/README.md)「终止批次的输入占用」人工核查流程处理，升级 **`<待填：链上故障负责人>`** |
| **钱包不符**（地址/密钥/模式错误） | ① 两资产 `wallet_address` 或 `lock_script_hash` 相同（CLI 报 `cWBTC hot wallet must differ...`）；② 地址与启动日志不符；③ `database_is_local_mock_not_real_wallet_db`；④ 热钱包内出现外来/畸形 cell（`skipped_cells > 0`，仅统计本钱包索引结果）；⑤ 库内排队申请含非法收款 lock（API 已拦截，若被人工写入异常行，盘点会因 `InvalidRecipient` 直接报错退出） | 停止补仓与服务启动；不发送任何测试或真实转账 | 仅记录公开地址前 12 位 + 后 8 位、`lock_script_hash`、文件权限（应为 0600），**不记录私钥**；升级 **`<待填：值班负责人>`** 核对挂载密钥、`.env` 与异常申请行 |
| **索引落后** | ① 外部补资已广播且节点可见，但盘点 `available_cells` 仍无该 outpoint 或 `unconfirmed_cells > 0`；② 索引仍返回旧已花费 cell（`lagged_spent_cells > 0`）；③ 在途输入从索引消失，出现 `in_flight_input_capacity_not_in_caught_up_indexer_see_tx_hex_outputs_plus_fee` | 不重复补资、不调低确认数、不从滞后索引重选旧 cell | 记录补资 `tx_hash`、节点确认区块高度、`indexer_tip_block`、连续两次盘点时间；在途金额以 `in_flight_output_capacity_shannons` + `in_flight_token_base` 对账；持续不追平升级节点/索引器运维 |
| **已有在途占用** | `all_wallet_inputs_occupied_by_in_flight_batches`、`in_flight_batches_hold_occupancy_until_confirmed_never_reuse`，或 `unconfirmed_cells > 0` 连带出现全占用 | 不拆分/合并在途 cell，不因节点暂时 `not_found` 就认定可释放；发送器本身会按原字节退避重播 | 列出在途 `batch_id` / `tx_hash` / `occupied_inputs`；若确认链上长期卡 mempool 或需追加独立输入，走第 3 节授权补仓，而非复用旧输入 |

### 4.2 脱敏操作记录模板（贴入工单）

```text
时间(UTC)：<YYYY-MM-DD HH:MM:SS>    值班人：<待填>    授权单号：<待填>
服务实例：<Compose 项目 / 主机>      模式：pudge-real   链：ckb_testnet（创世哈希已核对）
索引器高度：<indexer_tip_block>     确认门槛：<min_confirmations，默认4>   单批上限：<max_recipients，默认100>
CKB 热钱包：<地址前12位…后8位> / lock_hash：<前12位…>  可用：<cells / CKB>  在途：<cells>  未确认：<n>  可发前缀：<n>
cWBTC 热钱包：<地址前12位…后8位> / lock_hash：<前12位…> 可用：<普通CKB cells + CKB> / <代币cells + cWBTC>  在途：<cells>  可发前缀：<n>
stop_reasons：<原文>
判定缺口：A(CKB不足) / B(cWBTC代币不足) / C(cWBTC容量不足) / 其他：<说明>
补仓方案：<目标钱包、资产、金额、容量、预估手续费；资金来源 outpoint 已确认未占用在途：是/否>
授权人：<待填>  签名/广播执行人：<待填>  补资 tx_hash：<0x…>
补后盘点：<新 outpoint、确认数、max_fundable_queued_claims>  恢复时间：<UTC>
恢复核对：新批次 tx_hash=<0x…>，与旧在途输入零交集=是，重启未重发=是，找零回同一钱包=是
```

---

## 5. 热钱包密钥管理：部署、交接、重启核对与轮换

本节覆盖 issue #1 中「两把发放私钥的部署、交接和轮换」「容器 secret 挂载」「验证服务重启后仍使用预期的钱包地址」。以下行为均按当前源码核对（`faucet/src/pudge.rs` `load_secrets`、`faucet/src/main.rs`、`faucet/src/pudge_cwbtc.rs`、`faucet/compose.yaml`、`faucet/compose.dual-asset.yaml`）。

### 5.1 四类密钥/角色边界（先分清哪把钥匙管什么）

| 密钥 / 钱包 | 用途与签名范围 | 线上存放位置 | 负责角色（姓名由 owner 指定） |
| --- | --- | --- | --- |
| **CKB 热钱包发放私钥** | 只签原生 CKB 批次发放（及维护窗口内热钱包自身 `split`/`sweep`） | 线上容器 `/run/secrets/ckb-hot.json`（`0600` 文件挂载） | 保管人 `<待填：CKB热钱包密钥保管人>`；值班审批 `<待填：补仓授权人>` |
| **cWBTC 热钱包发放私钥** | 只签 cWBTC 批次发放（及维护窗口内 `split`/`sweep`） | 线上容器 `/run/secrets/cwbtc-hot.json`（双资产时挂载，`0600`） | 保管人 `<待填：cWBTC热钱包密钥保管人>` |
| **cWBTC 发行密钥** | xUDT 发行（架构 §1 红线：**保持离线**，热钱包只持流通代币 cell） | 离线保管，**绝不挂载到发放服务或 `faucet-ops` 容器** | 离线发行方 `<待填：cWBTC发行密钥保管人>` |
| **外部出资钱包私钥** | `faucet-ops replenish --secrets` 的资金来源签名（储备/运维钱包） | **可完全不放到线上服务器**：放在受控运维机的 `0600` JSON；线上只需热钱包公开 `ckt1` 地址 | 资方/出金负责人 `<待填：资方/出金钱包负责人>` |

> 为什么日常补仓用 `replenish` 能显著收窄线上私钥暴露面：常规 CKB 补货和备货不再需要在服务器上把「热钱包大额收进来再原地 `split`」，出资私钥留在运维机/离线受控环境，线上容器始终只挂载两把热钱包发放私钥（各自 0600、lock 互不相同）。

### 5.2 密钥文件格式、权限与容器 secret 挂载

- **文件格式**：JSON `{"private_key": "0x<64位hex>", "address": "ckt1..."}`。`address` 留空 `""` 时只按私钥推导；非空时校验其 lock script 必须与私钥推导出的 lock 完全一致（旧短地址 `ckt1qy…` 和 CKB2021 长地址 `ckt1qz…` 都接受，因为比对的是 lock 而不是字符串）。
- **权限校验（fail-closed）**：`load_secrets` 要求路径存在、是常规文件、权限位 `mode & 0o077 == 0`（`0600` 或更严）、私钥是合法 secp256k1 密钥、地址匹配（若非空）。任一失败直接报错，服务启动退出码为 `1`，**不回退 mock、不静默跳过**。
- **离线/运维出资密钥的静态加密**：外部出资钱包 JSON 日常可用 `gpg`/`age` 等加密保管；`load_secrets` **不直接接受加密文件或加密 keystore**，执行 `replenish` 前需临时解密为 `0600` 的裸 hex JSON 传给 `--secrets`，完成后立即安全删除临时明文副本。
- **Compose 挂载**：
  - `compose.yaml`：`secrets.ckb-hot.file = ${FAUCET_CKB_SECRET_FILE}`，服务与 `faucet-ops` 容器内目标路径 `/run/secrets/ckb-hot.json`，环境变量 `FAUCET_PUDGE_SECRETS=/run/secrets/ckb-hot.json`。
  - `compose.dual-asset.yaml`：叠加 `cwbtc-hot`（`file = ${FAUCET_CWBTC_SECRET_FILE}`）挂载到 `/run/secrets/cwbtc-hot.json`，环境变量 `FAUCET_PUDGE_CWBTC_SECRETS=/run/secrets/cwbtc-hot.json`；单 CKB 基础 `compose.yaml` 只挂载 CKB 一把密钥（此时 `FAUCET_REAL_CWBTC` 不要设为 `true`）。
  - 容器运行身份默认 `user: "${FAUCET_RUN_USER:-10001:10001}"`（UID/GID `10001`），`no-new-privileges:true`、`cap_drop: ALL`；`.env` 里只写**宿主密钥文件路径**，**私钥绝不写进 `.env` 或环境变量**（`FAUCET_PUDGE_SECRETS` 传的是路径）。
- **部署机权限操作步骤**：

  ```sh
  # 宿主密钥文件放在部署目录之外、仅授权账户可读的目录（例如 /etc/pudge-faucet/，目录 0700）
  sudo install -o 10001 -g 10001 -m 0600 /secure/staging/ckb-hot.json /etc/pudge-faucet/ckb-hot.json
  sudo install -o 10001 -g 10001 -m 0600 /secure/staging/cwbtc-hot.json /etc/pudge-faucet/cwbtc-hot.json
  # .env 中只配路径（与既有配置一致）：
  #   FAUCET_CKB_SECRET_FILE=/etc/pudge-faucet/ckb-hot.json
  #   FAUCET_CWBTC_SECRET_FILE=/etc/pudge-faucet/cwbtc-hot.json
  #   FAUCET_RUN_USER=10001:10001
  ```

  （Docker Desktop macOS/Windows 会映射文件权限可直接读取宿主 `0600` 文件；原生 Linux Docker 必须保证容器 UID `10001` 能读且文件 mode 不带 group/other 位。部署后在启动前清理 `/secure/staging/` 临时明文副本。）

### 5.3 验证服务重启后仍使用预期的钱包地址

重启/重新部署后按下面顺序核对（全程只读、不打印私钥）：

1. **看启动日志（仅在发送器开启 `FAUCET_NO_SENDER=false` 时打印地址）**：
   - 双资产：日志含 `faucet REAL Pudge CKB + cWBTC sender enabled`，字段 `ckb_wallet` 与 `cwbtc_wallet`（CKB2021 长地址）。
   - 仅 CKB：日志含 `faucet REAL Pudge CKB sender enabled`，字段 `wallet`。

   ```sh
   cd faucet
docker compose logs --since 10m faucet | grep "REAL Pudge"
   ```

2. **`--no-sender`（`FAUCET_NO_SENDER=true`）模式启动日志不打印地址**（源码 `main.rs` 只打印 `faucet sender DISABLED (--no-sender): intake-only mode`），且 `/api/config` 只含 `mode`/`network`/`assets`/`explorer`（不含地址）。此时用下面两个工具按 lock 核对：
   - `faucet-ops cells`（通过运维容器读挂载的密钥文件，自动完成 `0600` + 私钥地址一致性校验）：

     ```sh
     docker compose run --rm faucet-ops cells --secrets /run/secrets/ckb-hot.json
     # 双资产再看 cWBTC 热钱包：
     docker compose run --rm -v "${FAUCET_CWBTC_SECRET_FILE}:/keys/cwbtc-hot.json:ro" \
       faucet-ops cells --asset cwbtc --secrets /keys/cwbtc-hot.json
     ```

     首行 `钱包: ckt1qz... (ckb)` 即当前挂载密钥推导出的热钱包地址（`load_secrets` 已强制校验它与 `private_key` 匹配）。
   - `inventory_snapshot`：报告中的 `wallet_address` 与 `lock_script_hash` 来自密钥推导的 lock（见 §1.2/§1.3 命令；远程 RPC 需授权后加 `--allow-non-loopback`）。
3. **核对判定标准**：与交接台账/重启前记录比对 **lock script / `lock_script_hash`**（`ckt1qy…` 短地址与 `ckt1qz…` 长地址只要解码后 lock 相同就是同一钱包）；且 CKB 与 cWBTC 两个 `lock_script_hash` 必须互不相同（若相同，服务在启动阶段就会以 `cWBTC hot wallet must differ...` 拒绝启动）。若发送器开启日志里的地址、0600 文件推导地址、盘点 `lock_script_hash` 三者一致且与预期相同，即验证通过。将核对输出（脱敏，只含地址/lock_hash）贴入变更工单。

### 5.4 两把发放私钥的交接步骤

1. **生成与登记**：由指定保管人在安全环境生成新 secp256k1 密钥，写入 `0600` JSON（`address` 填 `ckt1qz…` 长地址）；登记**公网地址与 `lock_script_hash`** 到密钥保管台账（双人复核），台账绝不记录 `private_key`。
2. **安全传递**：仅通过加密密码管理器的一次性受控分享、或线下加密介质交接 JSON 文件；禁止 IM 明文、工单正文、邮件正文或命令行参数传私钥（命令行参数可能进 shell history / `ps`）。
3. **接收方独立验收（不回传私钥）**：接收方落地 `0600` 后用 `faucet-ops cells --secrets ...`（或离线运行一段只调 `load_secrets` 的工具 / `inventory_snapshot`）确认权限与「地址 ↔ 私钥」一致；再通过**独立第二沟通渠道**（如语音/视频当面核对）比对地址首尾与 `lock_script_hash` 前 12 位 + 后 8 位。
4. **旧副本清退与留痕**：交接完成并确认无误后，交接方安全删除交接用临时明文副本（含 staging 目录、下载目录）；双方在工单记录交接时间与非敏感标识（公开地址 / `lock_script_hash`、文件权限核对结果）。指纹核对优先用公开地址或 `lock_script_hash`，不要把私钥或私钥哈希交给任何第三方校验服务。

### 5.5 密钥轮换步骤（重要：换新私钥 = 换新地址，必须先搬余额！）

**源码事实**：发送器每次组批按 `self.lock`（由当前挂载的私钥文件推导）查询该 lock 的 `get_cells` 选输入（`faucet/src/pudge.rs` `live_cells`）。因此**如果只是把 `.env` 的 `FAUCET_CKB_SECRET_FILE` 换成另一把全新私钥然后重启**：
- 服务会立刻改用**新地址**作为热钱包，而**旧热钱包里的余额全部留在旧地址**、新地址是空的（直接断发）；
- SQLite 里 `input_occupancies` 记录的未释放 outpoint 属于旧 lock，与新 lock 的 cell 不会冲突，但旧在途批次仍需按原哈希完成确认跟踪（若新地址没钱，新批次会全部排队）。

因此轮换必须走「**先建新地址 → 维护窗口把旧热钱包余额 `sweep` 到新地址 → 切换挂载并重启 → 核对新地址与试发 → 旧私钥离线归档/销毁**」完整闭环：

1. **生成新密钥并审批**：离线生成新热钱包私钥（`0600` JSON），双人复核新地址与 `lock_script_hash`；确认新 lock 与另一把热钱包 lock 不同，且与旧 lock 不同；记录《密钥轮换审批单》（授权人、执行人、窗口时间、新旧地址/lock_hash）。
2. **维护窗口暂停并排空**：按 [`faucet-ops-cli.md`](faucet-ops-cli.md)「热钱包维护窗口」执行（`FAUCET_NO_SENDER=true docker compose up -d --no-deps faucet` + `inventory_snapshot` 核对无 `in_flight_batches`、无 `unclear`/`not_found` 未结在途）。若还有在途批次，**停止轮换并恢复原配置**，绝不在在途未清时搬余额。
3. **把旧热钱包余额一笔归集到新地址**：在维护窗口内用 `sweep`（来源 `--secrets` 是**旧热钱包密钥**，`--to` 传**新地址的 `ckt1` 字符串**）：

   ```sh
   # 原生 CKB 热钱包轮换（sweep --asset ckb 把全部未占用普通 CKB 汇总为一笔输出到 --to，不留找零）：
   docker compose run --rm \
     -v "/etc/pudge-faucet/old-ckb-hot.json:/keys/old-ckb.json:ro" \
     faucet-ops sweep --secrets /keys/old-ckb.json \
       --to ckt1qz...新CKB热钱包地址... --asset ckb \
       --tag rotate-ckb-YYYYMMDD --sender-paused-ack --send

   # cWBTC 热钱包轮换（代币 cell + 普通 CKB 一笔转新地址，代币守恒）：
   docker compose run --rm \
     -v "/etc/pudge-faucet/old-cwbtc-hot.json:/keys/old-cwbtc.json:ro" \
     faucet-ops sweep --secrets /keys/old-cwbtc.json \
       --to ckt1qz...新cWBTC热钱包地址... --asset cwbtc \
       --tag rotate-cwbtc-YYYYMMDD --sender-paused-ack --send
   ```

   先**去掉 `--send --sender-paused-ack` 做 dry-run** 核对输入/输出/目标地址/手续费（旧地址与 `--to` 必须不同，`sweep` 自身也拒绝同 lock）。注意：`sweep` 会跳过 `--db` `input_occupancies` 中仍保留的 outpoint（含 `rejected` 未释放项），若输出提示有 cell 被跳过，必须先在链上核实这些占用的真实结局，不能带着未解释 cell 强行切换。
4. **确认搬迁交易上链且新地址可花**：`status --tag rotate-... --wait 600` 至 `Committed`（退出码 `0`）；继续等满 `--min-confirmations`（默认 4）且索引器追平。用 `cells --secrets /keys/old-ckb.json` 核对旧热钱包剩余普通 CKB 已清空（或仅剩低于最低占用的粉尘，记录下来），用只读节点查询核对新地址 `get_cells` 已收到预期 cell 与代币量。
5. **切换密钥挂载并重启**：把新 `0600` JSON 用 `install -o 10001 -g 10001 -m 0600` 安装到正式路径（**建议换新文件名**，如 `/etc/pudge-faucet/ckb-hot-v2.json`，保留旧文件只读归档以便回滚核查），修改 `.env` 的 `FAUCET_CKB_SECRET_FILE`（或 `FAUCET_CWBTC_SECRET_FILE`）指向新文件，然后恢复发送器：

   ```sh
   docker compose up -d --no-deps faucet
   ```

   （回滚注意：若切回旧 `.env` 密钥路径，地址会切回旧 lock，所以回滚前必须确保旧 lock 内有余额或已完成对账；不要在没有资金的新旧地址之间盲目来回切。）
6. **重启后地址核对与小额试发**：严格按 §5.3 核对启动日志 `ckb_wallet`/`cwbtc_wallet`（应等于**新地址**）与 `inventory_snapshot` `lock_script_hash`；随后发一笔受控小额测试领取（或观察自然申请批次），确认新批次输入来自新 lock、交易 `Committed`、找零回到新地址，旧批次历史记录与哈希不变。
7. **旧私钥处置**：连续观察无异常、确认旧地址无任何残余可用资金与未确认交易后，将旧私钥移入**离线加密归档**（仅用于历史审计，绝不再挂载到运行容器）或按审批执行销毁，并在工单记录归档/销毁人与日期。

> **边界提醒**：密钥轮换（换 lock）与「服务重启后仍用原地址」（不换 lock）是两件不同的事。日常容器重启、`docker compose up -d` 重建只要 `.env` 密钥路径未变且宿主文件未被替换，推导出的 `lock_script_hash` 就不变；每次例行重启后花 10 秒按 §5.3 核对一次 `lock_script_hash` 即可。

---

## 附录 A. 隔离环境合成数据逐项核对记录（本单实测）

所有示例数字均使用仓库现有工具在 loopback stub + 合成 0600 密钥 + 临时隔离 SQLite 上实测，未触真实链、真实资金或广播：

- **脱敏证据 JSON**：[`../evidence/task-1f520198ea-oncall-three-gaps-drill.json`](../evidence/task-1f520198ea-oncall-three-gaps-drill.json)（三缺口独立复现 + 停手条件）；首轮全链路证据见 [`../evidence/task-8c8b1323b6-inventory-replenishment.json`](../evidence/task-8c8b1323b6-inventory-replenishment.json)。
- **合成钱包**（仅本次演练临时生成，私钥已随临时目录删除）：CKB `ckt1qyqpwaat0qtglgmenzr02u9x97xnwtxncquqmdjp9z`；cWBTC `ckt1qyqgjnxwsls9eg6zxuqljvsxs2gqlvn6tnfqyaafxd`。
- **复跑基线**：`bash faucet/scripts/verify-inventory-replenishment.sh`（离线 70 项测试 + 8 步端到端演练 PASS）。下表 S0–S7 是在该脚本基础上，用同一套现有二进制（`pudge_stub` / `faucet` / `inventory_snapshot`）加测三缺口拆分的临时封装演练：stub 启动参数为 `--ckb-cells 1 --ckb-capacity-ckb 15000 --cwbtc-token-cells 1 --cwbtc-token-amount-base 10000000000 --cwbtc-token-capacity-ckb 200 --cwbtc-plain-cells 1 --cwbtc-plain-capacity-ckb 10000 --no-auto-confirm`，按 S3（CKB +5,000）→ S4（CKB +15,000；cWBTC 仅 +1×100 cWBTC@200 CKB）→ S5（cWBTC +2,000 普通 CKB）分次调用 `POST /__control {"replenish": ...}`，S6 追加 `--min-confirmations 5000`，未新增或修改任何仓库代码。

| 核对步骤 | 合成数据 / 命令要点 | 实测结果 |
| --- | --- | --- |
| S0 初始健康 | CKB 1×15,000 CKB；cWBTC 1×(100 cWBTC@200 CKB) + 1×10,000 CKB；无排队 | CKB 可用 1 cell / 15,000 CKB；cWBTC 可用 2 cell / 10,200 CKB / 100 cWBTC；`stop=['no_queued_claims']` |
| S2 在途占满 + 索引滞后 | 先发 10,000 CKB 与 100 cWBTC 各 1 笔（`--no-auto-confirm` 停在 `broadcast`），再各排 1 笔，开 `indexer_lag=true` | CKB 可用 0 / 在途 1 / `max_fundable=0`；cWBTC 可用 0 / 在途 2 / `max_fundable=0`；均报 `all_wallet_inputs_occupied_by_in_flight_batches` |
| S3 缺口 A 细分 + 缺口 B | 暂停发送器；CKB 补 1×5,000 CKB（<10,000 收款额）；cWBTC 不补 | CKB 可用 5,000 CKB → `insufficient_ckb_for_outputs_min_change_and_fee`；cWBTC 可用 0 → `insufficient_cwbtc_token_balance_replenish_token` |
| S4 缺口 A 补齐、缺口 C 独立复现 | CKB 再补 1×15,000 CKB（合计 2 cell / 20,000 CKB）；cWBTC 只补 1×(100 cWBTC@200 CKB) | CKB `max_fundable=1`；cWBTC `available_token_cwbtc=100` 但容量仅 200 CKB（<407.00002 CKB），`max_fundable=0` → `insufficient_ckb_capacity_for_recipients_token_change_plain_change_and_fee` |
| S5 缺口 C 补齐 | cWBTC 再补 1×2,000 CKB 普通 cell（合计 2,200 CKB） | cWBTC 可用 2 cell / 2,200 CKB / 100 cWBTC，`max_fundable=1`，缺口全部解除 |
| S6 未确认模拟 | `inventory_snapshot --min-confirmations 5000`（stub tip=4096，cell block=16，确认数 4080<5000） | 全部候选 cell 进入 `unconfirmed_cells`，出现 `unconfirmed_cells_wait_min_confirmations_and_indexer_tip`（同时因可用为 0 连带出现全占用提示） |
| S7 恢复发送并确认 | 重启发送器 → 批次 3（CKB 2 输入 20,000 CKB，手续费 1,512 shannons）与批次 4（cWBTC 2 输入 2,200 CKB / 100 cWBTC，手续费 1,877 shannons）→ `auto_confirm=true` | 4 笔申请全部 `confirmed`；`queued=0`、在途=0；CKB 找零 2 cell 共 `14,999.99997028 CKB`，cWBTC 找零 4 cell 共 `11,999.99996246 CKB`、代币 0；新输入 `0xdede…`/`0xdfdf…`/`0xe0e0…` 与旧在途 `0xaaaa…`/`0xbbbb…`/`0xcccc…` 零交集 |
| 负向门禁 | ① 两资产传同一密钥文件；② 非回环 `--rpc https://testnet.ckb.dev` 不带放行参数；③ 对 mock 模式库盘点 | 分别拒绝：`cWBTC hot wallet must differ...`、`refusing non-loopback RPC/indexer...`，mock 库报 `database_is_local_mock_not_real_wallet_db`；不存在的库路径直接报错且不建库 |

## 附录 B. 待填项与未验证边界

### 当前状态更新（`replenish --asset cwbtc` 已补齐）

- **已落地（代码 + 离线验证）**：`faucet-ops replenish` 现已同时开放 `--asset ckb`（缺口 A / 缺口 C）与 **`--asset cwbtc`**（缺口 B，Pudge cWBTC 代币多输出直转补仓）。`--asset cwbtc` 采用显式三参数 `--count N --token-amount T（单位 cWBTC）--cell-capacity C（单位 CKB，≥146 CKB）`，与 CKB 的 `--outputs`/`--amount` 严格互斥；只选合法固定 Pudge cWBTC 代币 cell（代币>0、16B LE data）与普通 CKB cell，确定性贪心选币并逐枚 `get_live_cell` 复核；目标热钱包只收 N 枚精确面额/容量的代币 cell，代币找零（≥146 CKB 且 ≥实际占用，精确命中代币数时不产出代币找零）与普通 CKB 找零（≥61 CKB 且 ≥实际占用，手续费从此扣）均只回出资钱包自身；`cell_deps` 带 sighash dep + cWBTC code dep；强制校验代币守恒、容量守恒和 `--max-fee-ckb`（默认 0.01 CKB）硬顶。默认 dry-run、`--send` 无 ack/无热钱包私钥签名、`<tag>.json` 原子防覆盖、`.pending` 认领与 `status`/`resend`/`release` 闭环与 CKB 版完全一致；`resend` 额外绑定证据 `asset`/输入 outpoint/输出容量与 `token_base`/`fee_shannons` 与存盘 `tx_hex` 一致，篡改 `kind` 或 `asset` 均 fail-closed。
- **离线验证**：`faucet-ops` 28 项单元测试、`local-mock` 全量测试（含新增 `ops_replenish_cwbtc_against_stub` 端到端与原有 `ckb` replenish / `split` / `sweep` 回归）以及 `bash faucet/scripts/verify-inventory-replenishment.sh` 全部通过。旧版 `asset="ckb"` 证据与台账无需迁移即可由新版 `status`/`resend`/`release` 处理。
- **真实链演练与镜像发布状态（2026-12-27 已闭环）**：
  - **镜像**：`ghcr.io/retricsu/ckb-faucet-ops:v0.1.9`（含 `replenish --asset cwbtc`）与 `ghcr.io/retricsu/ckb-faucet:v0.1.9` 已通过 `faucet-release` 工作流发布（run `52066646339` 全部成功，digest 与标签经 GHCR registry API 复核）。线上正在运行的服务容器仍由原部署方决定是否升级；`replenish` 在外部运维机执行不依赖线上服务镜像版本。
  - **真实链演练回填记录**（Pudge `ckb_testnet`，发送器全程未停、未触碰线上热钱包私钥文件、未使用 `--sender-paused-ack`；链上核验在外部运维机用公共 indexer + 双 RPC `get_live_cell` 按发送器候选条件完成，未直读线上 SQLite）：

    | 演练项 | 时间 (UTC) / 目标热钱包 | 命令参数（`replenish --send`） | `tx_hash` / 区块 | 手续费 (shannons) | 补前 → 补后（满 4 确认且索引追平） | 证据 |
    | --- | --- | --- | --- | --- | --- | --- |
    | 原生 CKB 缺口 A/C（2026-12-26） | 2026-12-26 05:30 UTC / `ckt1qyqrxwqhtskwff7rnzum2qdkqxz7dgshc4dqn0qk6p` | `--asset ckb --outputs 5000,5000`（2 枚 × 5,000 CKB 普通 CKB） | `0x47b10a635bc9c79e2ac076d0ee7e1f5cfc5bc36064b248146aba024228ac61c8` / `23510871` | `2,705` | 普通 CKB live cell 3 枚 / `4,269,999.99959959 CKB` → **5 枚 / `4,279,999.99959959 CKB`**（+2 枚独立 cell、+10,000 CKB，原 3 枚均在）；找零回出资钱包 | [`../evidence/replenish-live-report-2026-12-26.md`](../evidence/replenish-live-report-2026-12-26.md) |
    | cWBTC 缺口 B 小额（2026-12-27） | 2026-12-27 05:45 UTC / `ckt1qyqtscf9rpxx9c3skqq4q2ev7pw03rdafwtqa69mru` | `--asset cwbtc --count 2 --token-amount 100 --cell-capacity 200`（2 × 100 cWBTC @ 200 CKB） | `0x9987747163958bc29337cfd6d8bbc5f8bb713e86c6ba91757bebc59487be8cd1` / `23521843` | `2,705` | 代币 cell 3 枚 / 39,800 cWBTC → **5 枚 / 40,000 cWBTC**（+2 枚、+200 cWBTC；新 outpoint `<tx>:0x0`、`<tx>:0x1`，均 `live` 且满足发送器 `live_candidates` 条件）；代币守恒=0 差额，代币找零与普通找零回出资钱包 | [`../evidence/replenish-cwbtc-live-report-2026-12-27.md`](../evidence/replenish-cwbtc-live-report-2026-12-27.md) |
    | cWBTC 缺口 B 大额少枚（2026-12-27） | 2026-12-27 06:42 UTC / `ckt1qyqtscf9rpxx9c3skqq4q2ev7pw03rdafwtqa69mru` | `--asset cwbtc --count 10 --token-amount 10000 --cell-capacity 200`（10 × 10,000 cWBTC @ 200 CKB） | `0x7690dba3b6e55cea62fa85a225805b07f2bff20379c9e76f120ccf0914d0a666` / `23522267` | `3,794` | 代币 cell 5 枚 / 40,000 cWBTC → **15 枚 / 140,000 cWBTC**（+10 枚、+100,000 cWBTC；新 outpoint `<tx>:0x0`..`<tx>:0x9` 全部 `live` 且满足发送器候选条件；补前 5 枚原 cell 均在）；代币守恒=0 差额，找零回出资钱包 | [`../evidence/replenish-cwbtc-10x10000-live-report-2026-12-27.md`](../evidence/replenish-cwbtc-10x10000-live-report-2026-12-27.md) |

  - **仍未做 / 边界保持不变**：① 仅支持固定 Pudge cWBTC type script（不支持其他代币）、不自动触发补仓、跨机/跨空证据卷不共享 `.pending` 台账；② **未制造测试领取单去验证「新补 cell 被线上发送器实际挑中切分发出」的自然出金闭环**（且第二笔 10,000 cWBTC/枚为大面额，首次发放切分产生的找零需重等 4 确认）；③ **未直读线上 SQLite 跑 `inventory_snapshot` 回填线上库 `available_cells` 字段**，需要部署方在部署机按 §3.5 第 6 步用线上库盘点补一条归档。

### 历史范围决策存档（PR #29，已被上文 `--asset cwbtc` 补齐取代）

- **历史记录（2026-12-25，PR #29，当时仅开放 CKB）**：当时按 issue #1 补充项「先只做 CKB」分支，`replenish` 首期仅开放 `--asset ckb`，`--asset cwbtc` 曾明确报错，过渡期缺口 B 走 §3.2 外部手工工具。该限制已在本次变更中解除，上文 `--asset cwbtc` 口径与 §0/§2.1/§3.5 为现行有效口径。

### 首轮 CKB 补仓验证存档（PR #29）

- **已落地（代码 + 离线验证）**：本 PR 在 `faucet-ops` 新增 `replenish --asset ckb`（外部出资钱包一笔 N 个指定面额普通 CKB 输出 + 出资钱包自身找零，默认 dry-run，`--send` 无需热钱包私钥与 `--sender-paused-ack`，拒绝 `<61 CKB` 找零与自转，并额外拒绝受保护热钱包 lock（容器内挂载的热钱包密钥/环境路径自动保护 + `--protect-address`），保留 `--max-fee-ckb` 默认 `0.01` 上限，金额十进制定点解析最多 8 位小数，`.pending` 预过滤与带 `kind` 记录的原子认领，`status`/`resend`/`release` 闭环且免 ack 重播同时校验证据与台账 `kind`）。离线 `pudge_stub` e2e（`faucet/tests/ops_cli.rs` `ops_replenish_against_stub`）已验证：广播确认后目标 stub lock 的 `cells` 恰好新增 N 枚对应面额 cell、找零回出资钱包精确匹配、容量与手续费守恒、tag 防覆盖、SIGKILL 中断后 `resend` 原字节（`tx_hex` 一致）续跑、在途重复重播不重复入账、篡改/旧版台账 `kind` 无法绕过 ack、`release` 后拒绝 `resend`。`pudge_stub` 顺带修正了同一 outpoint 重复 `send_transaction` 时重复物化输出的保真度问题（按 outpoint 去重 + 持锁原子处理 `auto_confirm` 切换，与「一笔交易只生效一次」一致），并在 `/__stats` 的 `transactions` 中附带记录完整 `tx_hex` 便于复核。
- **（PR #29 存档口径，现已解除）cWBTC 范围决策**：首期 `replenish` 曾仅开放 `--asset ckb`（当时传 `--asset cwbtc` 明确报错）……（历史描述保留存档；现行已支持 `--asset cwbtc`，请以上方「当前状态更新」及 §0/§2.1/§3.5 为准）——当时覆盖原生 CKB 热钱包（缺口 A）与 cWBTC 热钱包普通 CKB 容量缺口（缺口 C），过渡期缺口 B 按 §3.2 由外部持币钱包转固定 Pudge cWBTC 代币 cell。
- **与 #25 的关系**：日常 CKB 补仓与预拆备货走 `replenish` 后不再依赖热钱包内原地 `split`，#25 的「运行时动态暂停发送器」优先级可降为兜底需求；`split` 保留在 `faucet-ops` 并继续要求维护窗口与 `--sender-paused-ack`。
- **仍需 owner/授权人员线下完成（本 PR 不代填、不伪造）**：
  1. `<待填>` 负责人姓名：值班负责人/补仓授权人、CKB 与 cWBTC 热钱包密钥保管人、外部出资钱包资方/出金负责人、签名与广播执行人、链上故障升级人（职责边界见 §0 与 §5.1）。
  2. **真实 Pudge 小额 `replenish` 演练**（链上部分已于 2026-12-26 / 2026-12-27 完成并回填见上文「真实链演练回填记录」表，覆盖原生 CKB 2×5,000 CKB 与 cWBTC 2×100、10×10,000 cWBTC）：链上交易哈希、确认区块、补后 `get_live_cell` 库存与守恒均已落盘证据；**尚未在部署机直读线上 SQLite 跑 `inventory_snapshot` 核对库内 `available_cells`**（外部核验已按发送器链上候选条件完成），在部署机补跑一次后该项即完整收口。后续新批次演练可复用回填模板：

     ```text
     Pudge 演练日期(UTC)：<YYYY-MM-DD HH:MM:SS>   执行人：<姓名>   审批单号：<编号>
     出资钱包地址：<ckt1...>   目标热钱包地址/lock_hash：<ckt1... / 0x...>   tag：<replenish-...>
     命令面额：<--outputs ... 或 --count N --amount X>   手续费(shannons)：<实测值，<=1000000>
     补资 tx_hash：<0x...>   所在区块/达到4确认时间：<block_height / UTC>
     补前 available_cells / plain_ckb：<n>   补后(满4确认且索引追平) available_cells / 新增N枚outpoint：<n / 列表>
     发送器是否全程未停：<是>   热钱包私钥文件是否未接触：<是>
     ```
  3. **容器内实跑与生产密钥轮换演练**：运维镜像 `Dockerfile.ops` 的构建与 `verify-ops-image.sh` 已在 GitHub Actions CI（含 `v0.1.9` 发布流水线）通过并发布 `ckb-faucet-ops:v0.1.9`；**仍需在生产/预发环境按步骤实跑并归档记录的是**：① 生产容器 secret 挂载后重启服务的地址核对（§5.3，核对重启前后 `lock_script_hash` 不变）；② 真实密钥轮换搬迁演练（§5.5）与部署机线上 SQLite `inventory_snapshot` 补后盘点（§3.5 第 6 步）。

### 历史首轮演练记录边界（2026-12-12 前后，保留存档）

- **早期待填项**：早期草稿中的生产告警阈值已在 §3.6 给出带实测依据的初版口径；值班负责人、补仓授权人、资方/出金负责人、签名与广播执行人、链上故障升级人仍待 owner 填具体人选。
- **loopback 保真边界（持续适用）**：`pudge_stub` 不执行 CKB lock/type 脚本或 xUDT 链上脚本验证（代币守恒由 `replenish`/`sweep` 本地不变量与真实节点 `validate_cwbtc_tx` 保证，stub 测试断言输入输出代币与容量账面守恒）；真实公网内存池传播、索引器延迟、重组与多节点视图差异需以真实 Pudge 演练核对。
