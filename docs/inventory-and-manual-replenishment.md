# Pudge 双资产库存盘点口径与人工补仓操作稿（含本地隔离演练证据）

任务：`task_8c8b1323b6`。依据：已合入本地 `main` 的预发布准备（容器构建 / `FAUCET_*` 配置 / loopback stub）与 `docs/architecture.md` §5「批量发放与输入库存」。
脱敏证据：[`../evidence/task-8c8b1323b6-inventory-replenishment.json`](../evidence/task-8c8b1323b6-inventory-replenishment.json)。

> **值班入口**：值班人员直接执行的速查清单、三缺口对照、Compose 盘点与授权恢复步骤见
> [`dual-asset-replenishment-runbook.md`](dual-asset-replenishment-runbook.md)（含三缺口独立隔离演练记录
> [`../evidence/task-1f520198ea-oncall-three-gaps-drill.json`](../evidence/task-1f520198ea-oncall-three-gaps-drill.json)）；本文保留权威选币口径、实现边界与首轮全链路证据，避免双份说明漂移。

**范围与红线**：仅交付只读盘点口径、人工补仓操作稿与本地隔离演练工具；不建设生产库存 HTTP 接口、不做自动补仓、不接真实链、不动真实钱包或资产、不广播任何真实转账（实际转账签名与广播留待后续明确授权）、不部署、不切流、不推远程、不改生产权限、不变更 Context。旧站兼容、UI、备份恢复、故障处置均不在本单范围。

## 1. 交付物与改动边界

| 路径 | 性质 | 作用 |
| --- | --- | --- |
| `faucet/src/inventory.rs` | 新增只读库模块 | 只读打开 SQLite（`read_only(true)`，不建库、不跑迁移、不写 `meta`），核对单个热钱包的可用 / 在途占用 / 拒绝占用 / 索引滞后已花费 / 未确认 / 异形 cell，并复用发送器的纯选币函数计算可负担前缀与停止原因 |
| `faucet/examples/inventory_snapshot.rs` | 新增运维 CLI | 操作员只读盘点入口（文本或 `--json`）；默认强制 loopback RPC/索引器，拒绝非回环地址（除非显式 `--allow-non-loopback`） |
| `faucet/examples/pudge_stub.rs` | 向后兼容扩展 | 保留原默认库存不变；新增可选初始库存参数、`POST /__control`（开关自动确认、模拟索引滞后、向同一热钱包注入外部补仓 cell），并在 `/__stats` 记录每笔交易的手续费/找零/代币守恒与同钱包已确认找零输出 |
| `faucet/tests/inventory.rs` | 新增离线集成测试 | 2 项测试：全链路补仓演练（真实引擎 + 发送器 + 在途 + 索引滞后）与 cWBTC 代币不足 / CKB 容量不足区分及只读连接不建库验证 |
| `faucet/scripts/verify-inventory-replenishment.sh` | 新增可复跑演练脚本 | 用真实 `faucet` 二进制 + `pudge_stub` + `inventory_snapshot` 一键复跑库存耗尽 → 在途保持排队 → 同钱包补仓 → 恢复发放 → 重启不重发，并输出脱敏证据 JSON |
| `faucet/src/lib.rs`、`faucet/src/pudge.rs` | 最小只读接线 | `pub mod inventory;`；`select_fundable_run` 改为 `pub(crate)` 供盘点复用；新增 `PudgeSecrets::lock_script()` 只读访问器 |

**生产路径核对**：未复现 `sender.rs` / `pudge_cwbtc.rs` 交易构造或广播状态机缺陷，因此未修改任何生产发放逻辑。开发过程中由新测试捕获的两处问题均位于本次新增的盘点/桩代码（盘点初版汇总在途 cell 时未按 `batch_asset` 过滤两个钱包、桩初版在 mempool `pending` 阶段提前暴露找零输出），已在合入前修复并由测试/演练覆盖。

## 2. 双资产库存盘点口径（architecture §5）

### 2.1 钱包隔离与权威数据源

- **两个独立热钱包分开对账**：原生 CKB 热钱包（`--pudge-secrets`）与专用 cWBTC 热钱包（`--pudge-cwbtc-secrets`）推导出的 lock script 必须不同；盘点以 lock script hash 标识钱包，仅展示公开地址，绝不读取或输出私钥明文。
- **SQLite `input_occupancies` 是在途防重用的权威依据**：只要批次处于 `batched` / `broadcast` 且 `rejected_at IS NULL`，其全部输入 outpoint 一律视为在途占用，**即使索引器仍返回该 cell 且节点 `get_live_cell` 仍报 `live`，也绝不计入可用库存**。
- **实模式库校验**：若库标记为 `mock` 或含 `mock_inputs` 行，报告 `database_is_local_mock_not_real_wallet_db`，不得拿 mock 库对账真实热钱包。

### 2.2 读数时点与一致性

- 每次盘点记录本地开始读数时间 `read_at_unix`（UTC 秒）、`indexer_tip_block` 与 `indexer_tip_hash`、确认深度门槛 `min_confirmations`（默认 4）、单批人数上限 `max_recipients`（与发送器 `--sender-max-recipients` 默认 100 对齐，同时报告全量 `queued_claims` 与下一批候选数 `batch_candidate_claims`）以及每个在途批次的节点实时状态（`accepted` / `confirmed` / `not_found` / `rejected` / `unclear`）。
- **非跨系统原子快照**：SQLite 读取、索引器 `get_cells` 与节点 `get_transaction` / `get_live_cell` 分步完成，先读完 SQLite 再发起 RPC，全程不持有数据库写事务或读事务跨网络等待。若发送器正在出块/广播，两次读数之间状态可能推进；需要静态对账时应先暂停发送器（或 `--no-sender` 启动），再执行盘点。
- **索引追平后的在途金额还原**：在途/拒绝批次已花费的输入在索引器追平后不再出现在 `get_cells` 中，此时 `in_flight_capacity_unknown_cells` 明确标出索引不可见的输入数，并从 SQLite 已持久化的签名交易 `batches.tx_hex` 解码输出总容量 `in_flight_output_capacity_shannons`（总输入容量 = 输出总容量 + 手续费）与 cWBTC 代币总输入（由代币守恒，全部代币输出之和 = 输入），避免把「索引不可见」误读为「在途金额为 0」。

### 2.3 单位口径（避免 CKB 与 cWBTC 混算）

| 项目 | 存储 / 链上单位 | 展示与换算 |
| --- | --- | --- |
| CKB 容量与手续费 | shannons（`1 CKB = 10^8 shannons`） | 报告同时给出 `*_shannons` 与 8 位小数 CKB 字符串 |
| CKB 申请 `claims.amount_base` | **整数 CKB**（`10_000` / `100_000` / `300_000`） | 注意与链上 shannons 相差 `10^8`，构造输出时才乘 `10^8` |
| cWBTC 代币数量 | 8 位小数基础单位（`1 cWBTC = 100_000_000`），链上 16 字节小端 | 每笔申请固定 `10_000_000_000` base = `100 cWBTC` |
| 输入 / 批次 / 申请数 | 整数计数 | outpoint 统一为 `0x<32B tx_hash>:<output_index>` |
| 区块高度 / 时间戳 | 整数块高 / UTC unix 秒 | 确认数 = `indexer_tip_block - cell_block_number` |

### 2.4 cWBTC 三维联合判断（代币 × CKB 容量/手续费 × 可分配输入）

对目标批量 `N`（不超过 `--sender-max-recipients`）必须同时满足：

1. **代币余额**：可用 cWBTC 代币 cell 合计 `≥ N × 100 cWBTC`（`10_000_000_000 × N` base）。只接受固定 Pudge cWBTC type script（`code_hash=0x25c29dc3…0975bb`、`hash_type=type`、36 字节 args `0x9a108653…00000000`）且 data 恰为 16 字节的 cell；其他 type script 或畸形 data 计入 `skipped_cells`。
2. **CKB 容量与手续费**：与发送器 `select_cwbtc_prefix` 完全一致的保守预检为
   `代币输入容量 + 普通 CKB 可用容量 ≥ N × 200 CKB + 146 CKB（代币找零最小占用）+ 61 CKB（普通找零最小占用）+ 2,000 shannons（费用余量）`。
   - 代币 cell 自带的 CKB 容量可计入总容量；0 余额代币找零 cell 按 `(amount, outpoint)` 排序会优先被选入，其 146 CKB 容量可被利用。
   - 实际构造时 SDK `check_balance` 还按 128 KiB 估算体积预留约 `0.00131 CKB`（不足则返回 `CapacityNotEnough` 保持排队，不会部分落库）；最终手续费按签名体积/节点 cycles 重量 + 1,000 shannons 余量收取，且不得超过 `--pudge-cwbtc-max-fee-ckb`（默认 `0.01 CKB = 1,000,000 shannons`）。
3. **可分配输入数量**：上述候选还必须满足已确认（`≥ min_confirmations`）、不在 `input_occupancies` 中、且经节点 `get_live_cell` 逐项复核 lock/type/capacity/data 为 `live`。若索引器有候选但全部未通过节点复核，盘点直接报错而非误报零余额。

原生 CKB 钱包则复用 `select_fundable_run`（跳过不可支付的头部大额申请，找零须 `≥ 61 CKB`，临时费用下限 600 shannons，最终费用由节点 `estimate_cycles` 决定）。

### 2.5 索引滞后与停止条件

盘点输出的 `stop_reasons` 与处置口径：

| 停止原因 | 含义 | 操作员动作 |
| --- | --- | --- |
| `no_queued_claims` | 无排队申请 | 无需补仓；可关注可用库存水位 |
| `all_wallet_inputs_occupied_by_in_flight_batches` | 可用输入为 0，全部押在在途批次 | **禁止**从滞后索引重选旧输入；等在途确认或人工补仓 |
| `insufficient_cwbtc_token_balance_replenish_token` | 可用代币不足 100 cWBTC | 向同一 cWBTC 热钱包补 cWBTC（同时核对容量） |
| `insufficient_ckb_capacity_for_recipients_token_change_plain_change_and_fee` | 代币够但 CKB 容量/找零/费用不足 | 向同一 cWBTC 热钱包补普通 CKB 或高容量代币 cell |
| `insufficient_ckb_for_outputs_min_change_and_fee` / `no_available_ckb_cells_replenish_same_wallet` | CKB 容量不足或无可用 CKB cell | 向同一 CKB 热钱包补普通 CKB cell |
| `queued_backlog_exceeds_current_fundable_prefix_partial_batch_only` | 只能组部分前缀批次 | 可发部分，其余继续排队；评估是否追加补仓 |
| `unconfirmed_cells_wait_min_confirmations_and_indexer_tip` | 新补 cell 确认数不足或索引器 tip 未到 | 等待 ≥4 确认且索引器追平后再读 |
| `foreign_or_malformed_cells_excluded_from_inventory` | 存在非 cWBTC type script 或畸形 data | 排除在可发库存外，人工核查来源 |
| `in_flight_input_capacity_not_in_caught_up_indexer_see_tx_hex_outputs_plus_fee` | 在途输入已被追平的索引器移除 | 以报告中的 `tx_hex` 输出总容量与 cWBTC 代币总量对账，容量差额即手续费 |
| `rejected_batch_occupancy_kept_for_manual_review` | 终态拒绝批次仍持有占用 | 按 `faucet/README.md` 人工核查流程处理，绝不自动释放 |

## 3. 人工补仓操作稿

> **授权边界**：以下步骤仅包含只读核对、缺口计算与转账方案编制。构造、签名和广播任何真实链上转账均须取得**后续单独明确授权**，由受控运维流程执行；私钥只存于 0600 受限文件，绝不粘贴到工单、聊天或日志。

### 3.1 补前只读盘点与缺口计算

```sh
cd faucet
cargo run --offline --locked --example inventory_snapshot -- \
  --db /var/lib/faucet/pudge-dual.db --asset all \
  --secrets /run/secrets/ckb-hot.json --cwbtc-secrets /run/secrets/cwbtc-hot.json \
  --rpc http://127.0.0.1:18114 --indexer http://127.0.0.1:18114
```

1. 确认 `mode=pudge-real`、两个 `lock_script_hash` 不同且与启动日志中的热钱包地址一致。
2. 需要静态对账时先暂停发送器，记录补前盘点（可用、在途、拒绝占用、未确认、异形 cell）。
3. 按目标批量 `N` 计算补仓量并预留找零与费用：
   - **CKB**：若目标发 `N` 笔最大面额（如 `N × 300,000 CKB`），单个补充 cell 建议 `≥ N × 300,000 + 61 CKB + 0.01 CKB`；小额批次（如 10,000 CKB）建议补 `20,000 CKB` 级别独立 cell，避免产生低于 61 CKB 的尘埃找零。
   - **cWBTC**：建议按 `N` 枚 `100 cWBTC @ 200 CKB` 精确面额补充代币 cell（精确覆盖时代币找零为 0），另补 1 枚普通 CKB cell（至少 `146 + 61 CKB + 费用余量`，实盘建议数千 CKB 以便后续合并/找零）；或补充单枚高容量代币 cell + 普通 CKB cell。

### 3.2 转账前核对清单

- [ ] **资产类型**：原生 CKB 转账输出必须无 type script 且空 data；cWBTC 必须是 Pudge xUDT（`0x25c29dc3…0975bb` / `type` / 36B args），16 字节小端金额，非主网或其他测试代币。
- [ ] **钱包归属**：收款地址与对应 0600 密钥文件推导的 Pudge 地址（`ckt1…`）逐字符一致；CKB 与 cWBTC 热钱包地址不同；代币找零与普通 CKB 找零地址均回到**同一热钱包 lock**，绝不填第三方找零地址。
- [ ] **输入安全**：资金来源交易**不得花费**任何在途批次（`batched`/`broadcast`）或已拒绝批次占用的 outpoint；若采用热钱包自转拆分/合并，只能花费已确认且未占用的自有 cell。
- [ ] **费用与找零**：核对预估手续费（默认 1000 shannons/KW + 1000 shannons 余量，硬上限 0.01 CKB）、收款输出数量与金额、代币守恒及两类找零容量（代币 ≥146 CKB，普通 CKB ≥61 CKB）。
- [ ] **依赖与门禁**：cell deps 含已验证的 sighash dep 与 cWBTC code dep（`0xbf6fb538…#0`）；节点 chain=`ckb_testnet` 且创世哈希匹配 `0x10639e08…3f9606`。

### 3.3 授权执行后的补后确认

1. 在获得明确授权并完成广播后，等待链上确认（默认 ≥4）且索引器 `get_indexer_tip` 越过该区块。
2. 重新运行 `inventory_snapshot`：确认新 outpoint 出现在 `available_cells`（而非 `unconfirmed_cells` 或 `skipped_cells`），可用代币、CKB 容量和 `max_fundable_queued_claims` 符合预期；在途旧批次的占用保持不变。
3. 恢复发送器，观察排队申请按原顺序组批发放：
   - 新批次输入与历史在途批次输入两两不交；
   - 旧批次仍按原哈希推进，不重发、不改字节；
   - 全部确认后再次盘点，核对 `queued_claims=0`、在途占用清零、手续费与找零回到同一热钱包。

## 4. 本地隔离演练与实测证据

### 4.1 可复跑命令

```sh
# 全部离线锁定测试（66 项：lib 16 + intake 10 + inventory 2 + pudge 18 + pudge_cwbtc 10 + sender 10）
cd faucet && cargo test --offline --locked

# 一键端到端演练（真实 faucet 二进制 + loopback stub + 合成 0600 密钥 + 隔离 SQLite）
bash faucet/scripts/verify-inventory-replenishment.sh \
  --evidence-out evidence/task-8c8b1323b6-inventory-replenishment.json
```

### 4.2 演练场景与补前/补后盘点实测

初始库存刻意压到只够一批：CKB 钱包 1 枚 `15,000 CKB` 普通 cell；cWBTC 钱包 1 枚 `100 cWBTC @ 200 CKB` 代币 cell + 1 枚 `10,000 CKB` 普通 cell。stub 关闭自动确认，使批次 1（CKB，哈希 `0xe9883e0a…7165`）与批次 2（cWBTC，哈希 `0xbe73965d…75a`）停留在 `broadcast`（内存池 `pending`）。随后提交第二波申请（cWBTC 同 IP 立即重试实测返回 HTTP 429，验证 60 秒冷却未被绕过；隔离库内预置一条较早的排队申请作为 backlog）。

| 阶段 | CKB 可用 / 在途 / 可发前缀 | cWBTC 可用 / 在途 / 可发前缀 | 关键观测 |
| --- | --- | --- | --- |
| S1 首批广播后（索引已追平） | 可用 0 cell / 在途 1 cell（索引不可见，见 `tx_hex` 输出 14,999.99998540 CKB）/ 0 | 可用 0 cell / 在途 2 cell（精确代币 100 cWBTC，`tx_hex` 输出 10,199.99998123 CKB）/ 0 | 两个钱包可用库存归零；在途金额由存库签名交易还原而非归零 |
| S2 耗尽 + 索引滞后（补前） | 0 cell / 1 cell / 0；`queued=1` | 0 cell / 2 cell / 0；`queued=1` | 索引器仍返回已花费旧 cell 为 live，发送器多轮 tick 仍保持排队，`send_calls=2` 不增 |
| S3 同钱包补仓后、索引仍滞后 | 0 cell / 1 cell / 0 | 0 cell / 2 cell / 0 | 外部补仓 cell 已注入同一热钱包，但索引未追平时仍不可分配 |
| S4 索引追平、发送器恢复前 | 1 cell（`0xdddd…#0`，`20,000 CKB`）/ 1 cell / 1 | 2 cell（`0xdede…#0` 100 cWBTC@200 CKB + `#1` 2,000 CKB）/ 2 cell / 1 | 仅新补仓 cell 可用；旧在途输入原样保留 |
| S5 恢复发放并全部确认后 | 2 cell 找零（`4,999.99998540` + `9,999.99998540` = `14,999.99997080 CKB`）/ 0 / 0 | 4 cell 找零（2 枚 0 cWBTC@146 CKB + `9,853.99998123` + `1,853.99998123` = `11,999.99996246 CKB`，代币余额 0）/ 0 / 0 | 4 笔申请全部 `confirmed`，4 个不同交易哈希，`send_calls=4` |

**费用与守恒实测**（stub `/__stats`）：
- CKB 批次 1（15,000 CKB 输入 → 10,000 CKB 收款 + 4,999.99998540 CKB 找零）与批次 3（20,000 CKB 输入 → 10,000 CKB 收款 + 9,999.99998540 CKB 找零）：手续费均为 `1,460 shannons`（`0.00001460 CKB`），远低于 `0.01 CKB` 上限。
- cWBTC 批次 2（200 CKB@100 cWBTC + 10,000 CKB → 100 cWBTC@200 CKB + 0 cWBTC@146 CKB + 9,853.99998123 CKB）与批次 4（200 CKB@100 cWBTC + 2,000 CKB → 100 cWBTC@200 CKB + 0 cWBTC@146 CKB + 1,853.99998123 CKB）：手续费均为 `1,877 shannons`，代币输入 = 输出 = `10,000,000,000` base，容量收支精确闭合。
- 新批次输入（`0xdddd…#0`、`0xdede…#0/#1`）与在途批次输入（`0xaaaa…#0`、`0xbbbb…#0`/`0xcccc…#0`）完全不交；重启 `faucet` 进程后申请状态不变，`send_calls` 恒为 `4`。

## 5. 实测边界与未验证风险

- **stub 保真边界**：loopback stub 校验 molecule 编码并跟踪已花费 outpoint、在途确认开关与同钱包已确认找零，但**不执行 CKB lock/type 脚本或 xUDT 链上验证**（由真实引擎的签名与 `validate_cwbtc_tx` 覆盖）；真实 Pudge 的内存池传播、索引器延迟、重组与多节点视图差异未验证。
- **快照非原子性**：盘点跨 SQLite、索引器与节点多次 RPC，不是同一区块高度上的原子快照；运行中盘点可能读到相邻时刻的状态组合。
- **容量预检保守性**：cWBTC 预检使用 2,000 shannons 费用余量，SDK `check_balance` 内部按 128 KiB 预留约 0.00131 CKB；边界容量下发送器会返回 `Ok(None)` 继续排队而非出错。
- **容器回归限制**：本次曾运行既有 `verify-container-dual-asset.sh`，新镜像构建成功且容器转为 `healthy`，但 Docker Desktop 的 `host.docker.internal` 回环转发在等待领取确认时超时（已清理容器/卷/镜像）；宿主级真实二进制 + 同一 loopback stub 的演练已完整通过，容器内网络路径未在本轮复验。
- **生产操作未验证**：真实热钱包补资、授权转账广播、备份恢复、自动补仓与生产监控告警均未验证，需另行授权与专项演练。

## 6. 独立只读复核（Pi · kimi-coding / kimi-for-coding）

按任务要求邀请 Sentinel（Pi `kimi-coding` / `kimi-for-coding`，Kimi K2.8 Preview）对未提交改动做独立只读复核：

- **首轮结论**：**Pass（无致命/阻断打回项）**，确认 SQLite 严格只读、双钱包隔离、`input_occupancies` 在途防重权威、选币复用与范围克制均成立；同时提出 2 项中危收尾项（复核沙箱无 shell，未独立重跑测试）：
  1. **P2-1（批上限口径）**：盘点原先扫描全部排队申请，未按发送器 `--sender-max-recipients` 截断，长队列下会高估单批前缀。已修复：`InventoryQuery` 与 CLI 增加 `max_recipients`（默认 100），候选查询改为 `LIMIT ?` 与 `Sender::oldest_queued` 对齐，同时单独统计全量 `queued_claims` 与总金额，并补充 `max_recipients=1` 截断测试。
  2. **P2-2（索引追平后在途金额归零）**：原实现仅从索引器结果填充在途容量/代币，索引追平后静默显示为 0，且文档 S1 行与证据 JSON 不一致。已修复：从持久化签名交易 `batches.tx_hex` 解码输出总容量与 cWBTC 守恒代币总量，新增 `in_flight_capacity_unknown_cells` 显式标记索引不可见输入，更新文档 S1 表述并重新生成证据 JSON。
- **回归验证**：修复后 `cargo clippy --offline --locked --lib --example inventory_snapshot --example pudge_stub --test inventory -- -D warnings`（0 警告）、`cargo test --offline --locked`（66 项全部通过）及 `verify-inventory-replenishment.sh`（PASS）均通过。
