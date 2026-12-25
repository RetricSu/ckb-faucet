# 双资产热钱包人工补仓值班 Runbook（CKB + cWBTC）

> **适用对象**：运维值班人员。目标是在队列因库存不足停滞时，用 5 分钟判读缺口、走对授权补仓流程，并确认恢复发放。
> **权威口径与边界**：选币算法、字段完整定义与首轮端到端演练见 [`inventory-and-manual-replenishment.md`](inventory-and-manual-replenishment.md)；容器启动样例见 [`../faucet/compose.yaml`](../faucet/compose.yaml) 与 [`verification-container-dual-asset.md`](verification-container-dual-asset.md)。本文只保留值班执行所需的命令、判读和停手路径，不重复展开设计推导。
> **安全红线**：本仓库**没有**自动补仓或补资转账命令。盘点工具严格只读；真实补资的签名与广播必须在仓库外由获授权人员执行。私钥只存于 0600 受限文件，**绝不**粘贴到工单、聊天、终端回显或日志。本手册不假设值班人员拥有生产权限。

---

## 0. 值班速查清单（先看这一屏）

| 问题 | 判定与动作 |
| --- | --- |
| **什么时候补？** | 同时满足：① 对应资产 `queued_claims > 0`；② `max_fundable_queued_claims < batch_candidate_claims`（下一批凑不满，含 `= 0`）。`no_queued_claims`（无排队）时不补；若 `max_fundable_queued_claims = batch_candidate_claims < queued_claims`（如能发满 100 笔、第 101 笔起排队），报告会出现 `queued_backlog_exceeds_current_fundable_prefix_partial_batch_only`，属于正常下一批等待，无需立即补仓；只有连当前批上限都装不满且水位不足时才追加。 |
| **补哪个钱包、什么资产？** | **看钱包，不看申请资产名**：<br>① CKB 申请卡住 → 只往**原生 CKB 热钱包**补**普通 CKB**；<br>② cWBTC 代币不足 → 往**专用 cWBTC 热钱包**补 **Pudge cWBTC 代币 cell**；<br>③ cWBTC 容量/手续费不足 → 往**同一专用 cWBTC 热钱包**补**普通 CKB**（或高容量代币 cell）。<br>两个热钱包 lock script 必须不同，严禁互转或补到第三方地址。 |
| **待谁确认？** | 值班运维盘点并出具《补仓方案单》 → **`<待填：补仓授权人/值班负责人>`** 审批 → **`<待填：资方/出金热钱包负责人>`** 核对出金来源 → **`<待填：签名与广播执行人>`** 在受控环境签名、广播。角色未定前一律视为未授权，只读停手。 |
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
| **B. cWBTC 代币不足** | 专用 cWBTC 热钱包 | 可用普通 CKB 充足（如 2,000 CKB），但 `available_token_cwbtc = 0`（或 `< 100`），`max_fundable=0` | `insufficient_cwbtc_token_balance_replenish_token` | 往**专用 cWBTC 热钱包**补固定 Pudge cWBTC 代币 cell（如 1 枚 `100 cWBTC @ 200 CKB`）；**只补普通 CKB 无法解决** |
| **C. cWBTC 钱包普通 CKB 容量/手续费不足** | 专用 cWBTC 热钱包 | 代币够（如 `100 cWBTC`），但全部可用容量只有 `200 CKB`（代币 cell 自带容量），`max_fundable=0` | `insufficient_ckb_capacity_for_recipients_token_change_plain_change_and_fee` | 往**同一专用 cWBTC 热钱包**补**普通 CKB**（如 +2,000 CKB，使总容量达 2,200 CKB），或补高容量代币 cell；**只补 CKB 热钱包无效** |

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
4. **外部补资用新 outpoint**：从热钱包以外的资金源转入，或在热钱包内只用**已确认且未占用**的自有 cell 做拆分/合并；严禁用另一批在途交易的未确认找零或未确认输入补仓。

---

## 3. 人工补仓执行步骤

> 以下步骤中，值班运维只执行**只读核对与方案编制**；步骤 3.2 的签名与广播须取得**后续单独明确授权**，由受控流程执行。

### 3.1 补前核对（地址、网络、缺口）

- [ ] **网络门禁**：节点 `get_blockchain_info.chain == "ckb_testnet"`，创世哈希为 `0x10639e0895502b5688a6be8cf69460d76541bfa4821629d86d62ba0aae3f9606`（盘点工具会自动校验，不匹配直接报错）。
- [ ] **地址核对**：收款地址必须是 Pudge 测试网 `ckt1…`（主网 `ckb1…` 会被拒绝）。用对应 0600 密钥文件推导地址/锁脚本，与运行实例启动日志、`/api/config` 模式（`pudge-real`）及盘点输出 `wallet_address` / `lock_script_hash` 核对（**以锁脚本/`lock_script_hash` 一致为准**：旧短地址 `ckt1qy…` 与长地址 `ckt1qz…` 是同一钱包；`--no-sender` 只接单模式启动日志不打印热钱包地址，此时以 `/api/config`、0600 密钥推导结果与盘点结果三方互核）。
- [ ] **双钱包区分**：确认 CKB 与 cWBTC 地址不同，本次要补的是哪一个（对照第 2.1 节表格）。
- [ ] **在途对账**：记录补前快照：可用 outpoint 列表、`in_flight_batches` 的 `tx_hash` 与节点状态、`unconfirmed_cells`、`skipped_cells`。若发送器在运行，需要精确对账时先暂停（`docker compose stop faucet` 或停止进程）。
- [ ] **编制《补仓方案单》**（示例数字均为演练值，非生产建议）：
  - 目标钱包地址、资产类型（普通 CKB / Pudge cWBTC xUDT）、金额与 cell 容量（如 cWBTC `100 cWBTC @ 200 CKB` + 普通 CKB `2,000 CKB`）；
  - 资金来源 outpoint（确认未占用任何在途/拒绝批次输入）、预估手续费（硬上限 `0.01 CKB`）、找零地址（必须回同一热钱包）。

### 3.2 授权签名与广播（仓库外受控执行）

1. 值班运维将《补仓方案单》提交 **`<待填：补仓授权人>`** 与 **`<待填：资方/出金负责人>`** 审批。
2. 授权签名执行人使用受控钱包工具构造交易并复核：
   - 原生 CKB 输出：`type = null`，`data = 0x`；
   - cWBTC 输出：固定 Pudge xUDT type script，16 字节小端金额；代币输入总量 = 收款输出 + 代币找零；
   - cell deps 包含已验证的 sighash dep 与 cWBTC code dep（`0xbf6fb538…f5f#0`）；
   - 变更/找零均回对应热钱包自身地址，手续费 ≤ 上限。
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

- **待填项**：生产告警阈值（可用 cell 数 / 最低 CKB 与 cWBTC 水位）、值班负责人、补仓授权人、资方/出金负责人、签名与广播执行人、链上故障升级人。
- **未验证项**：loopback stub 不执行 CKB lock/type 脚本或 xUDT 链上验证；真实公网内存池传播、索引器延迟、重组与多节点视图差异未在本单验证；Docker daemon 未运行，第 1.3 节 Compose 拷库命令按 `compose.yaml` 静态核对，未做容器内实跑；生产真实补资、密钥轮换、备份恢复与监控告警均未验证，需另行授权与专项演练。
