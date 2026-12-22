# Pudge 高峰吞吐与多实例并发边界实测报告

任务：`task_a45e186580`。实测日期：2026-12-12。依据：`docs/architecture.md` §4–§7、真实 Pudge cWBTC 试发报告（`verification-faucet-cwbtc.md`）、索引滞后/在途输入隔离回归与人工补仓演练（`inventory-and-manual-replenishment.md`）。

**当前设计约束不变**：本服务是**单发送进程**架构。多实例测试仅用于确认同库边界，**不得**据此把未验证的多写者/双发送器直接用于部署，也不扩大成多写者架构重构。

## 1. 测量条件与红线

| 项目 | 本地基线与多实例探索 | 真实 Pudge 小样本 |
| --- | --- | --- |
| 网络 | 仅 `127.0.0.1` 回环（真实 release `faucet` 二进制 + `examples/pudge_stub` 合成 RPC/索引器） | 共享公开节点 `https://testnet.ckb.dev`（无已授权专用真节点，**未做持续高压**） |
| 数据库 | 每次场景独立 `mktemp` 临时 SQLite（`WAL` + `synchronous=FULL` + `busy_timeout=5000ms`），跑完清理 | 专用隔离库 `.secrets/task-a45e186580/db/pudge-small.db`（gitignored，全新建库） |
| 钱包与资产 | 合成随机测试地址 / `pudge_stub` 生成的合成 0600 密钥（不对应任何真实链上资金） | 本任务新生成的两把专用热钱包 + 4 个任务自有收款地址；资产仅来自公开测试水龙头（offckb / faucet-cwbtc） |
| 红线遵守 | 未用网络盘、未打开任何现有库、未运行「不同数据库共用一把钱包」、未触碰主网/现网/未授权服务器，未部署、未推送 | 正常频率只读探测（每方法 5 次）+ 小批量试发 + 3 秒间隔确认轮询；未向公开 RPC 打负载 |

脱敏证据：
- [`../evidence/task-a45e186580-local-bench.json`](../evidence/task-a45e186580-local-bench.json)：本地回环基线、冷启动竞态、单/双接单、同库双发送器与 10ms 双发送器争用压测。
- [`../evidence/task-a45e186580-pudge-small-sample.json`](../evidence/task-a45e186580-pudge-small-sample.json)：真实 Pudge 只读延迟基线、3 笔真实批次哈希/区块/cycles/手续费/守恒、RPC 代理逐方法延迟与库存前后对照。

---

## 2. 核心结论

1. **同宿主「多接单进程（`--no-sender`）+ 单发送器 + 同一个本地 SQLite 文件」在功能与数据不变量上成立**：25/100/200 并发入口、50 路并发同 `request_id` 重试、双接单实例共享 600,000 CKB/IP 与 300,000 CKB/地址限额均精确串行化，全程 0 个 `SQLITE_BUSY`、0 个 500、0 个重复申请、0 个跨批共用 outpoint、0 个重复发放。
2. **空库同时冷启动存在迁移竞态（新发现）**：最终一轮 5 次让 2 个进程同时打开同一个全新空 SQLite 库，**3 次**有一个进程直接退出（exit 1；此前一轮为 4/5）：分别报 `database is locked`（code 5）、`duplicate column name: batch_id`（0002 迁移 `ALTER TABLE` 竞态）、`UNIQUE constraint failed: _sqlx_migrations.version`。**运维边界：多实例部署前必须由单个进程先完成建库/迁移（如先启动一次 `--no-sender`），禁止多进程同时冷启动空库。**
3. **接单吞吐 ≠ 发放吞吐**：
   - 回环 HTTP 接单 p50 约 2.4–6.7 ms、p95 约 15–80 ms；单 IP 受默认额度硬约束，10,000 CKB 面额最多 60 笔/24h（600,000 CKB），超出即返回 HTTP 429；cWBTC 单 IP 60 秒冷却内仅 1 笔。
   - 发放速率由 `--sender-max-recipients`、轮询间隔、确认窗口和可用输入/找零解锁共同决定：mock 确认 400ms + 每批 20 人时约 **71–77 申请/秒**；真实 Pudge 引擎接 stub 时 85 笔申请（60 CKB + 25 cWBTC）在 **0.20–0.32 秒**内全部组批广播（5 批，20/20/20/5/20），受控确认窗口后约 2.2 秒被节点标记为 `committed`。
4. **同库双发送器（隔离探索）未破坏数据不变量，但会放大 RPC 且不在支持边界内**：
   - `persist_batch` 的 `BEGIN IMMEDIATE` + 条件更新 `WHERE status='queued'` + `input_occupancies` 主键，使竞争失败的批次**整体回滚**；超时重播也只重发已持久化的原字节/原哈希，不产生第二笔付款。
   - 非主键恒真的双重防重核验：Rust 测试直接解码 `batches.tx_hex` 比对各批输入交集（附共享 outpoint 负向检出用例）；Python 脚本校验 stub `spent_outpoints` 集合大小 == 各批交易输入数之和（本轮 5/5 场景均为 `True`）。
   - 代价：两个进程各自独立轮询在途批次，`get_transaction` 调用量约翻倍（5 批场景 216 vs 111 次；10ms 争用场景 20 批产生 516 次 `get_live_cell`、31 次 `estimate_cycles`、493 次 `get_transaction`，约 35% 构造 RPC 浪费在竞争失败的批次上），且可能把队列拆成非最优批大小（曾观测到 `[1,20,20,20,4,20]` 6 批而非 5 批）。
   - 结论：**保留单发送器约束**，不建议双发送器上线；跨机高可用应走「整机故障停发 + 单实例接管 + 对账恢复」，而非多写者。
5. **真实 Pudge 单次完整双资产小样本（3 批，100 次代理 RPC 0 错误）**：在全新隔离库上一次跑通 4 笔接单（含 cWBTC 65s 冷却与 429 验证）、cWBTC 2 收款同批、原生 CKB 2 笔各 1 收款（原因见 §4.2），广播→1 区块 `committed`（DB `confirmed`）耗时 **24–52 秒**；共享公开 RPC 普通读延迟 p50 约 1.1–2.2 秒，而每次进程启动拉取 2.3 MB 创世块耗时 **51–68 秒**。样本量太小，**不能外推真实专用节点的高峰上限或长期失败曲线**。

---

## 3. 本地可重复基线与多实例对照表

### 3.1 回环 HTTP 接单 + Mock 发送器（单实例 vs 双接单 + 单发送器）

配置：`--sender-poll-ms 100 --sender-max-recipients 20 --sender-confirm-ms 400`，每次并发档位使用独立新库。前置先跑 50 路并发同 `request_id` 去重探针（消耗 1 笔 10,000 CKB 额度，故 100/200 并发档最多再接入 59 笔，合计 60 笔 = 600,000 CKB/IP 上限）。

| 拓扑 | 并发 | 成功(新) | 限额 429 | 失败/5xx | 接单 RPS | 接单耗时 p50 / p95 (ms) | 观测入队→广播 p50 / p95 (ms)* | 观测入队→确认 p50 / p95 (ms)* | 确认发放速率 (笔/秒) | 每批人数 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 单实例 | 25 | 25 | 0 | 0 | 481 | 2.4 / 28.6 | 129.2 / 195.3 | 636.8 / 702.2 | 35.6 | 1, 20, 5 |
| 单实例 | 100 | 59 | 41 | 0 | 746 | 3.5 / 26.7 | 156.1 / 296.6 | 708.6 / 787.6 | 74.9 | 20, 20, 20 |
| 单实例 | 200 | 59 | 141 | 0 | 527 | 4.3 / 15.1 | 183.1 / 252.7 | 667.2 / 809.9 | 72.8 | 20, 20, 20 |
| 双接单 + 单发送器 | 25 | 25 | 0 | 0 | 222 | 6.7 / 80.4 | 118.2 / 179.3 | 545.2 / 547.5 | 45.7 | 18, 8 |
| 双接单 + 单发送器 | 100 | 59 | 41 | 0 | 318 | 4.0 / 71.2 | 201.0 / 274.2 | 692.8 / 770.5 | 76.5 | 20, 20, 20 |
| 双接单 + 单发送器 | 200 | 59 | 141 | 0 | 334 | 6.2 / 70.8 | 190.5 / 330.9 | 750.1 / 830.6 | 71.0 | 1, 20, 20, 19 |

\* 计时起点为并发突发开始前，由客户端每 50ms 轮询观测（含 Python 线程调度，存在约 ±100ms 量化误差）；并发 25 档出现 `[1,20,5]` / `[18,8]` 是因为前置去重探针的 1 笔申请已被发送器先行组批。

补充说明：
- **去重与限额探针**：6 组场景全部满足「50 并发同参数重试 = 1 次新插入 + 49 次 `deduped:true` 返回原 ID；同 `request_id` 换金额 = HTTP 409」。Rust 离线回归另行覆盖「同地址并发 = 30 笔后触发 300,000 CKB/月地址上限；同 IP 不同地址 = 60 笔后触发 600,000 CKB/24h IP 上限」。
- **多源 IP 全部接单的并发（Rust 覆盖）**：macOS 未授权配置回环别名时，HTTP 客户端只能使用 `127.0.0.1` 单一源 IP，会撞上单 IP 额度上限。因此在离线 Rust 回归 `faucet/tests/concurrency.rs` 中通过 Axum `ConnectInfo` 注入 TEST-NET 独立源 IP，验证了双连接池共享同一 SQLite 时 **100 路同 `request_id` 并发重试（1 新 + 99 去重）及 200 路独立 IP 扇出全部 200 接入、0 错误**（该路径覆盖 Axum 路由 + JSON 校验 + `BEGIN IMMEDIATE` + WAL 提交，不经过内核 TCP 协议栈）。Python 回环脚本覆盖的是单源 IP（127.0.0.1）下 25/100/200 并发的真实 TCP/HTTP 接入与 429 限流边界。
- 双接单进程在同库 WAL 短写事务下未出现 `SQLITE_BUSY`；p95 尾延迟略高主要来自两个 Python 压测客户端线程池与进程间上下文切换，未改变正确性。

### 3.2 真实 Pudge 引擎 + 回环 `pudge_stub`（受控双资产批量）

配置：60 笔 CKB（HTTP 接入，单 IP 上限）+ 1 笔 HTTP cWBTC + 24 笔预置 cWBTC 排队夹具（独立 TEST-NET IP，绕开 60s/IP 冷却以测量发送端）= 85 笔；stub 初始关闭自动确认，全部广播后等待 2 秒再开启确认。注意：stub 的 `confirmed` 表示 stub 返回 `Committed`（块高 0x100），并非真实链上 ≥4 确认。

| 拓扑 | 全部接入 | 全部广播耗时 | 每批人数 | 广播→committed p50 / p95 (ms) | 入队→committed p50 / p95 (ms) | 广播次数 / DB批数 | 重复哈希广播 | 跨批输入不交(stub) | `get_live_cell` / `get_transaction` 次数 | 不变量 |
| --- | ---: | ---: | --- | ---: | ---: | ---: | ---: | --- | ---: | --- |
| 单实例（双资产实引擎） | 61 (+24) | 0.321 s | 20,20,20,5,20 | 2234.7 / 2242.7 | 2433.7 / 2439.8 | 5 / 5 | 0 | True | 235 / 111 | 全部通过 |
| 双接单 + 单发送器 | 61 (+24) | 0.294 s | 20,20,20,5,20 | 2179.2 / 2244.4 | 2405.9 / 2412.5 | 5 / 5 | 0 | True | 235 / 111 | 全部通过 |
| 同库双发送器 | 61 (+24) | 0.204 s | 20,20,20,5,20 | 2169.2 / 2175.4 | 2315.3 / 2322.2 | 5 / 5 | 0 | True | 235 / 216 | 全部通过 |
| 同库双发送器（10ms 争用，200 笔 CKB / 每批 10 人） | 200（DB 预置） | 0.207 s | 20 × 10 | — | — | 20 / 20 | 0 | True | 516 / 493 | 全部通过 |

\* 此前一轮双发送器运行中因竞争切分产生过 `[1,20,20,20,4,20]`（6 批、291 次 `get_live_cell`），进一步说明双发送器会浪费构造 RPC，不应作为生产拓扑。

### 3.3 不支持的边界：不同数据库共用同一把钱包（禁止直接运行）

本次**未运行**该拓扑，仅给出代码级证据：`input_occupancies` 仅存在于单个 SQLite 文件内；两个独立数据库各自从索引器读取同一热钱包的 live cells，会选中**完全相同的 outpoint** 构造不同收款人的交易并先后广播。后广播者将在节点侧遭遇输入冲突/`Dead` 拒绝，触发 `classify_rejection` 把该批申请标记为 `failed`（占用保留待人工核查），先广播者虽正常上链，但已造成同一钱包跨库双花尝试与业务失败单。因此严禁跨库共用钱包，也禁止把 SQLite 放在网络盘上多机挂载。

---

## 4. 真实 Pudge 小样本实测（专用钱包 + 公开测试资产）

### 4.1 资产来源与钱包（仅公开地址）

| 角色 | 地址 | 资产来源（公开渠道） |
| --- | --- | --- |
| CKB 热钱包 | `ckt1qyqqqu7l88fuwwg5t004hvwjujhtgulx4f3smex7jc` | offckb 公开测试网领取 3 × 10,000 CKB；本轮批次 1 实际花费 `0x35239a9d…c7d7ad#1`（前轮找零）+ `0x586cf4fb…58984#0` |
| cWBTC 热钱包 | `ckt1qyq2hvgv8qn9d6tfjl8w7ydxwmz6mdgyg53qrz8vnm` | faucet-cwbtc 公开领取 100 cWBTC：`0x37ae83c4…0b746f`、`0xe08761a3…82f1ab`（另含前轮找零 `0xf9b8866d…`#2/#3）；offckb 领取 10,000 CKB：`0x628d712e…3f0e2cf` |

私钥仅保存在工作区 gitignored `.secrets/task-a45e186580/keys/`（0600），证据与报告中不包含任何私钥字节。

### 4.2 单次完整端到端批次、确认窗口与守恒核对

在全新空库 `.secrets/task-a45e186580/db/pudge-dual-e2e.db` 上由 `pudge_small_sample.py` **单次连续完成**（非拼接多轮会话）：
1. `--no-sender` 启动真实双资产服务并自动迁移建库，只读盘点补前库存：CKB 可用 `19,999.99696976 CKB`（2 cells）；cWBTC 可用 `200 cWBTC / 10,399.99897859 CKB`（4 cells）。
2. 正常 HTTP 提交 2 笔 CKB（各 10,000 CKB，6.04ms / 1.68ms 返回 200）与 2 笔 cWBTC（各 100 cWBTC，间隔 65s 遵守 60s/IP 冷却，1.49ms / 7.71ms 返回 200）；cWBTC 立即重试实测返回 **HTTP 429**。
3. 对同一库启动发送器（`--sender-max-recipients 20 --sender-poll-ms 2000`），RPC 与 Indexer 分别经独立回环代理转发至官方公开端点，每 3s 轮询至全部 `confirmed`，再做补后盘点与链上守恒核对。

| 批次 | 资产 / 人数 | 交易哈希 | 输入 → 输出 | 手续费 | 体积 / cycles | 接单→广播 / 广播→1区块 committed | 核查时索引器确认数 |
| --- | --- | --- | --- | ---: | --- | --- | ---: |
| 1 | CKB × 1 | `0x6ccc570c37199788eda534089b0d257ba110c9d0b3dbd4e6a3f33c7421eb38c8` | 合并 2 枚 ~9,999.998 CKB → 10,000 CKB + 9,999.99695464 CKB 找零 | 1,512 shannons | 512 B / 1,649,915 | 4 s / **24 s** | 13 |
| 2 | cWBTC × 2 | `0xe5832799a70a4fbd8041f87c1d16890d766c7e965a45420bab2794bffb3a314e` | 2 × 100 cWBTC@200 CKB + 9,999.999 CKB → 2 × (100 cWBTC@200 CKB) + 0 cWBTC@146 CKB + 9,853.99895665 CKB | 2,194 shannons | 1,186 B / 1,676,362 | 4 s / **38 s** | 13 |
| 3 | CKB × 1 | `0x334aa0f165fea9280a5beceb43494b4042551477c8e2743ba970f3eb6bc7d7ad` | 批次 1 的两个输出（满 4 确认后）→ 10,000 CKB + 9,999.99693952 CKB 找零 | 1,512 shannons | 512 B / 1,659,737 | 5 s / **52 s** | 9 |

- **状态语义与找零解锁**：DB 的 `confirmed` 由 `PudgeNode::tx_status` 在节点返回 **1 区块 `Committed`** 时置位，**不等于 ≥4 确认**。上表「广播→1区块 committed」实测为 24 / 38 / 52 秒；批次 3 因需等待批次 1 找零达到 `--pudge-confirmations 4`（≥4 区块），从提交到广播实际等待约 205 秒（含 65 秒接单冷却与启动时间），发完后补后盘点时其找零仍因索引器 tip 未越过 `block+4` 而计入 `unconfirmed_cells`（`stop_reasons` 含 `unconfirmed_cells_wait_min_confirmations_and_indexer_tip`）。
- **守恒与跨批输入不交**：3 批代币输入 = 输出（200 cWBTC = 100 + 100 + 0），容量差额精确等于手续费（均 ≤ 0.01 CKB 上限）；链上 `get_transaction.inputs` 跨批两两不交（`onchain_cross_batch_inputs_disjoint = true`），`send_attempts = 1`，无重播、无拒绝。
- **为什么两笔 10,000 CKB 没进同一批？** 两枚初始 cell 合计 19,999.99696976 CKB，不足以同时覆盖 20,000 CKB 收款 + 61 CKB 最小找零 + 手续费；发送器先合并两枚 cell 发第 1 笔，等其找零满 4 个确认后再发第 2 笔。这真实展示了「输入库存粒度 + 61 CKB 找零门槛 + 4 确认解锁」对持续吞吐的约束。
- **失败曲线**：本次完整小样本共记录 100 次经双代理转发的 JSON-RPC 调用（节点 73 + 索引器 27），HTTP/RPC 错误均为 **0**；样本量不足以给出高峰失败率或长期失败曲线。

### 4.3 共享公开 RPC / 索引器延迟（正常频率，n<20 不列 p95）

只读基线（每方法 5 次顺序调用）与本次接单+发送期间经独立计时代理转发的统计：

| 方法（上游） | 调用次数 | min (ms) | p50 (ms) | max (ms) | p95 (ms) | 错误数 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `get_blockchain_info`（只读基线，节点） | 5 | 952.1 | 1585.8 | 2162.6 | n<20 略 | 0 |
| `get_indexer_tip`（只读基线，索引器） | 5 | 796.8 | 1103.2 | 1425.8 | n<20 略 | 0 |
| `get_block_by_number`（只读基线，节点） | 5 | 1153.3 | 2159.4 | 8214.4 | n<20 略 | 0 |
| `get_block_by_number`（**启动拉取 2.3MB 创世块**，接单+发送各 1 次） | 2 | 51,126.6 | — | **67,720.1** | n<20 略 | 0 |
| `estimate_cycles`（节点） | 4 | 1756.3 | 3292.8 | 4942.9 | n<20 略 | 0 |
| `get_blockchain_info`（门禁复核，节点） | 9 | 763.1 | 1174.6 | 8269.1 | n<20 略 | 0 |
| `get_block_hash`（门禁复核，节点） | 9 | 792.0 | 1490.3 | 3243.9 | n<20 略 | 0 |
| `get_live_cell`（节点） | 14 | 839.4 | 1289.2 | 3359.2 | n<20 略 | 0 |
| `send_transaction`（节点） | 3 | 807.0 | 962.2 | 1362.5 | n<20 略 | 0 |
| `get_transaction`（节点） | 32 | 837.6 | 1627.4 | 5896.0 | 3922.0 | 0 |
| `get_cells`（索引器） | 18 | 780.4 | 1774.0 | 5153.8 | n<20 略 | 0 |
| `get_indexer_tip`（发送期，索引器） | 9 | 854.6 | 1276.3 | 3503.7 | n<20 略 | 0 |

**关键瓶颈**：
1. **启动延迟**：`PudgeEngine::connect` 每次启动都调用 `DefaultCellDepResolver::from_genesis` 下载约 2.3 MB 创世块 JSON，本轮公开 RPC 上耗时 **51–68 秒**（专用节点或缓存 sighash cell dep 后可大幅缩短）。
2. **选币与门禁 RPC 放大**：每次启动 `verify_network` 与每次广播前门禁都会调用 `get_blockchain_info` + `get_block_hash(0)`；每次构造批次都会对全部未占用候选 cell 逐一调用 `get_live_cell`，并扫描 `get_indexer_tip` + `get_cells`。
3. **确认等待占用输入**：默认 `--pudge-confirmations 4` 下，单 cell 钱包发完一批后需等约 4 个区块才能释放找零继续发下一批；要支撑多批在途，必须预先拆分足够数量的独立已确认 cell。

---

## 5. 建议运行边界与可迁移压测参数

### 5.1 建议运行边界（当前代码不变更架构）

| 维度 | 建议边界 | 依据 |
| --- | --- | --- |
| 部署拓扑 | 单机 1 个发送器进程；可按需横向增加 `--no-sender` 接单进程，共享**同一个本地 SSD SQLite 文件**（WAL + FULL） | 同库多接单 0 锁错误；双发送器仅增加 RPC 放大与竞争回滚 |
| 建库与迁移 | 首次上线或升级迁移时，先单进程启动完成迁移，再启动其余接单进程 | 空库双进程同时冷启动 3/5 失败（`database is locked` / `duplicate column name: batch_id` / `_sqlx_migrations.version` 唯一冲突） |
| 单 IP / 单地址预期 | CKB 10,000 面额单 IP 60 笔/24h、单地址 30 笔/月；cWBTC 单 IP 60s 冷却、单地址 10min 冷却 | 实测 HTTP 429 精确触发；超过部分属正常限流而非服务故障 |
| 批量与库存 | `--sender-max-recipients` 20–100（按单笔金额与 cell 容量备货）；若希望 N 批同时在途，需预留 ≥ N 组独立已确认输入，避免找零未确认导致断流 | 61 CKB 最小找零 + 4 确认门槛实测 |
| 节点轮询 | 共享公开 RPC 保持默认 10s 轮询、仅小批试发；专用节点可从 `poll=1–2s`、`max_recipients=50–100` 起阶梯加压 | 公开 RPC 读延迟 p50 ~1.1–2.2s，启动创世块下载 51–68s |
| 监控指标 | 最老 `queued` 申请年龄、`batched/broadcast` 批次数、`input_occupancies` 占用数、可用已确认 cell 数、`get_live_cell`/`get_transaction` RPC QPS、拒绝批次数 | 对应本次观测到的找零锁定期与 RPC 放大瓶颈 |

### 5.2 迁移到已授权专用节点时的复跑参数

在获得专用 Pudge 节点授权后，保持同一套脚本不变，仅调整环境与规模（**切勿**将高并发参数指向 `testnet.ckb.dev`）：

1. **本地回归（任意机器可复跑，不触网）**：
   ```sh
   cd faucet
   cargo test --offline --locked                      # 70 项全部通过（含新增 concurrency 4 项）
   bash scripts/bench-throughput.sh --evidence-out ../evidence/rerun-local.json
   ```
2. **真实 Pudge 小样本（专用钱包 + 隔离库 + 正常频率）**：
   ```sh
   python3 faucet/scripts/pudge_small_sample.py --allow-public-testnet \
     --db .secrets/task-a45e186580/db/pudge-dual-e2e.db \
     --ckb-secrets .secrets/task-a45e186580/keys/ckb-hot.json \
     --cwbtc-secrets .secrets/task-a45e186580/keys/cwbtc-hot.json \
     --recipients-file .secrets/task-a45e186580/keys/ckb-wallet.toml \
     --out evidence/rerun-pudge.json
   ```
   脚本要求目标库为空库（或用 `--resume-existing` 显式恢复既有排队单），防止误发外来排队申请；迁移到 RPC/Indexer 分离的专用节点时分别传 `--rpc-url` 与 `--indexer-url`，两者经独立回环代理转发并分别统计延迟。
3. **专用节点阶梯压测（仅对已授权专用节点）**：
   - 通过 `pudge_small_sample.py --rpc-url http://<dedicated-node>:8114 --indexer-url http://<dedicated-node>:8114` 接入；
   - 阶梯：并发 25 → 100 → 200 → 500 接单；`--sender-poll-ms` 1000 → 200 → 100；`--sender-max-recipients` 20 → 50 → 100；双资产分别备货（CKB 每批 `N × 最大面额 + 61 CKB + 费用`，cWBTC 每批 `N × 100 cWBTC` + `N × 200 CKB` + 146 CKB 代币找零 + 61 CKB 普通找零 + 费用）；
   - 每档持续 ≥ 10 分钟并记录：p50/p95/p99 接单与确认延迟、`SQLITE_BUSY` 计数、每批人数、广播→入块→4 确认窗口、失败/拒绝曲线、节点 CPU/内存/磁盘 IO 与索引器滞后块数。未实测的 500+ 并发与长期失败率标记为「未测容量」。

面向线上目标的小流量验证、Actions 手动压测入口、成本上限与专用钱包测试币归集闭环，见后续方案稿 [pudge-online-load-test-plan.md](pudge-online-load-test-plan.md)（仅方案，执行需另行授权）。

---

## 6. 回归验证

| 检查 | 结果 |
| --- | --- |
| `cargo test --offline --locked --manifest-path faucet/Cargo.toml` | **70 项全部通过**（lib 16 + concurrency 4 + intake 10 + inventory 2 + pudge 18 + pudge_cwbtc 10 + sender 10） |
| `cargo clippy --offline --locked --manifest-path faucet/Cargo.toml --test concurrency -- -D warnings` | 0 警告（注：`--all-targets` 在既有 `src/main.rs:128`、`src/pudge.rs:979`、`tests/pudge.rs:1083` 上存在历史告警，本次未改动无关文件） |
| `bash faucet/scripts/verify-inventory-replenishment.sh` | PASS（库存耗尽 → 在途隔离 → 同钱包补仓 → 恢复发放 → 重启不重发） |
| 不变量断言（本地全部场景 + 真实小样本） | 重复 `request_id` = 0；跨批共用 outpoint = 0（Rust 解码 `tx_hex` 查交集 + Python 校验 `spent_outpoints == Σinputs`，非主键恒真断言）；孤儿批次成员 = 0；重复发放 = 0；cWBTC 代币与容量守恒全部成立 |

## 7. 独立只读复核（Pi · Kimi K2.8 Preview）

邀请 Sentinel（Pi `kimi-coding/kimi-for-coding`，Kimi K2.8 Preview，xhigh，只读）复核全部新增测试、脚本、证据与文档。首轮结论为**打回（不改业务代码，收尾测量与断言问题）**，9 项意见及处理如下：

| 项 | 严重度 | 意见摘要 | 处理结果 |
| --- | --- | --- | --- |
| 1 | 高（阻断） | `input_occupancies` 有 PRIMARY KEY，SQL `GROUP BY` 查重恒为 0；stub 也不拒双花 | 已修复：Rust 解码 `batches.tx_hex` 比对各批占用并查跨批交集（附负向检出测试 `payload_overlap_detector_catches_shared_outpoint`）；Python 校验 stub `spent_outpoints == Σtx.inputs`；真实链上核对各批 `get_transaction.inputs` 无交集 |
| 2 | 高（阻断） | 报告部分数字与 JSON 不一致（冷启动次数、争用 RPC/耗时）；Rust 与 Python 覆盖口径需分开 | 已按最终冻结的 `local-bench.json` 逐格重算 §2–§3 全部表格，明确区分 Rust 多源 IP 覆盖与 Python 单源回环 HTTP 覆盖 |
| 3 | 高（阻断） | 原小样本 JSON 由 `--resume-existing` 生成，仅含 2 笔 CKB 的发送期代理数据，缺 cWBTC 接单/429/发送记录 | 已在全新隔离库 `pudge-dual-e2e.db` 上单次完整跑通「4 笔接单 + cWBTC 429 冷却 + 双资产组批广播 + 确认 + 前后盘点」并更新证据与 §4 |
| 4 | 中（必须改） | `pudge_small_sample.py` 丢弃 `--indexer-url`，faucet 与基线探测均走错上游 | 已修复：RPC 与 Indexer 使用两个独立回环代理，基线 `get_indexer_tip` 走 `indexer_url`，任一公共地址均需显式授权 |
| 5 | 中（口径） | DB `confirmed` 是 1 区块 `Committed`，不是首次入块或 ≥4 确认 | 已在 §2/§4 拆列「广播→1 区块 committed」与「索引器确认数 / 找零再等 4 确认」，并修正 stub `confirmed` 语义说明 |
| 6 | 中（建议） | 延迟计时起点在 burst 结束后，最早批次被算成 ~4ms | 已改为 burst 开始前计时，重命名为 `observed_*_from_burst_start_ms`，并注明 50ms 轮询 + 线程调度的 ±100ms 量化误差 |
| 7 | 低（建议） | 进程早退不检测、wait 超时无 kill、启动等待偏紧 | 已加入早退检测、terminate→kill 兜底与日志关闭，启动健康检查放宽至 120s |
| 8 | 低（建议） | 缺二进制预检、非空库误发风险、死代码、秒级 request_id 易撞 | 已加入二进制与空库门禁、删除未用变量、`request_id` 改用随机后缀 |
| 9 | 低（建议） | n<20 时 p95 等于 max 易误导 | `summarize` 在 n<20 时省略 p95 并附说明，报告表格同步调整 |

Sentinel 最终复核结论：**Pass**（核心闭环；复核范围不含独立重跑测试与访问 `.secrets/`）。复核中提出的 5 项非阻断收尾（报告多 IP 文案精确化、负向测试补匹配占用以独立命中交集分支、stub 主场景不交校验失败即 raise、§4.1 补资哈希对齐本轮实际输入、删除 `if False` 死代码）均已在本轮一并修正。
