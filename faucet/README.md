# faucet — 本地接单服务 + 模拟批量发送器（双资产申请 API + SQLite 队列）

对应 `docs/architecture.md` 第 3–7 节的本地演示实现：接单、查询、状态、额度占用，
加上**确定性的模拟批量发送器**（SQLite + 本地 mock RPC；不接真实节点、钱包、资金、部署、签名）。
请求来源一律取连接对端 IP，不信任转发头。

## 快速启动

```sh
cd faucet
cargo run -- --db faucet.db --addr 127.0.0.1:3000
# 或先用 cargo test 验证行为
```

默认**启用**本地模拟发送器：按资产从 `queued` 取批（ID 先后、可配置上限），
持久化确定性模拟交易与输入占用后调用 mock RPC，驱动
`queued → batched → broadcast → confirmed`。

**只接单模式**（发送器完全关闭，申请恒为 `queued`）：

```sh
cargo run -- --db faucet.db --addr 127.0.0.1:3000 --no-sender
```

发送器相关配置（均有默认值）：

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--no-sender` | 关 | 关闭发送器，保留只接单模式 |
| `--sender-max-recipients` | 100 | 每批每资产最多收款人数 |
| `--sender-poll-ms` | 500 | 发送器轮询间隔（短轮询） |
| `--sender-confirm-ms` | 500 | mock 节点接受后多久确认 |
| `--mock-seed` | `faucet-local-demo` | 模拟输入 outpoint 的确定性种子 |
| `--mock-ckb-inputs` / `--mock-cwbtc-inputs` | 8 / 8 | 两资产各自的模拟输入库存数量 |

库存口径：每个 CKB 模拟输入 500,000 CKB，每个 cWBTC 模拟输入 1,000 cWBTC
（= 10 笔申请）。库存不足时按 ID 顺序能装多少装多少，其余保留 `queued`。

## 接口

| 方法与路径 | 行为 |
| --- | --- |
| `POST /api/claims` | 提交 `{asset, address, amount, request_id}`；成功返回 `{id, status:"queued", deduped}` |
| `GET /api/claims/{id}` | 查询申请，返回资产、地址、金额（`amount` 为提交单位精确整数，`amount_base` 为库存单位）、状态、`request_id`、`created_at`；已分批时附 `batch_id`、`tx_hash`、`batch_status`（同批成员返回同一交易哈希） |

幂等与冲突：`request_id` 全局唯一。相同 `request_id` + 相同规范化参数（资产 + 规范化 lock script + 金额）返回原记录（`deduped:true`，不重复占额度）；参数不同返回 `409 request_conflict`。收款身份是**规范化 lock script**：同一私钥的 legacy 短地址与 CKB2021 全地址视为同一收款人，共享额度。

错误：`400 invalid_request`（非法资产 / 非 Pudge 地址 / 非法金额 / 空 request_id）、`409 request_conflict`、`429 quota_exceeded`、`404 not_found`。公共响应不返回 `source_ip`（库内照常用于额度计算）。

## 额度规则（architecture §3，默认配置）

| | CKB | cWBTC |
| --- | --- | --- |
| 单次金额 | 10,000 / 100,000 / 300,000 CKB | 固定 100 cWBTC（8 位小数，库存单位 `amount_base` = 100×10⁸） |
| 地址限额 | 自然月 300,000 CKB（Asia/Shanghai，固定 UTC+8 的自然月） | 冷却 10 分钟；滚动 24h 3 笔 |
| IP 限额 | 滚动 24h 600,000 CKB | 冷却 60 秒；滚动 24h 30 笔 |
| 全局 | — | 滚动 24h 200 笔 |

接单即占额度。幂等重试不重复占用。

## 发送器语义（architecture §5/§6）

- **组批**：每轮每资产取 `status='queued' ORDER BY id LIMIT <上限>`；写事务外完成读取和
  确定性 mock 交易构造（`sha256(JSON(tx))`，可用存库的 `tx_hex` 复核重算；正式版会用
  CKB 的 blake2b-256 和真实交易字节）。
- **短写事务**（`BEGIN IMMEDIATE`）：建批次 → 原子领取仍 `queued` 的申请
  （`UPDATE ... WHERE status='queued'`，行数不符即整批回滚）→ 插入输入占用
  （outpoint 为主键，最后一道防线）。同一申请不会进两批，同一模拟输入不会分给两批。
- **事务外 RPC**：交易、批次成员、输入占用持久化之后才调用 mock RPC，只发送已存库的
  字节。接受后同一短事务推进整批 `broadcast`；确认轮询到达门槛后推进 `confirmed`。
- **RPC 不确定（最小保护）**：保留原哈希与占用，批次停在 `batched`；下一轮用同一存库
  字节重发，绝不重建交易。不做完整重启重播、故障注入矩阵或实际签名。
- **迁移 `0002_sender.sql`**：`batches`、`claims.batch_id`（可空，迁移前旧行照常读写）、
  `mock_inputs`（两资产独立库存）、`input_occupancies`。已应用库启动时自动补迁。

## 事务与并发

`POST /api/claims` 的全部校验和写入在一个短写事务内完成（architecture §4：写事务只做本地校验、写记录和占用），
事务用 SQLx `pool.begin_with("BEGIN IMMEDIATE")` 开启：SQLite `WAL` + `synchronous=FULL` +
`busy_timeout(5s)` 下写者由数据库串行化，并发重试只会写一行；`Transaction::commit/rollback`
保证请求 future 被取消时连接不会带着未结束的写事务回到连接池（幂等重试返回原 ID 的路径同样正常提交）。
`request_id` 上的唯一索引是最后一道防线。

## 地址支持

自包含的 bech32/bech32m + CKB 地址解码（`src/address.rs`），测试向量由根 crate 的
ckb-sdk 5.1.0 交叉验证。接受：CKB2021 全格式（bech32m，hash_type 限 0/1/2/4，3 为保留值拒绝）、
legacy 短地址（secp256k1-blake160 sighash）、legacy full-data / full-type。拒绝主网（`ckb1…`）与
legacy multisig / anyone-can-pay 短索引（后续版本可加常量放开）。cWBTC 资产进一步只收
标准 Pudge secp256k1 sighash lock（正确 code_hash、hash_type=type、20 字节 args，
legacy/CKB2021 等价编码均可）；CKB 资产维持上述较宽范围。

## 测试

```sh
cargo test
```

覆盖（原有 15 项）：双资产合法接单、同请求并发重试只写一行、同请求换参数冲突、CKB 月度额度并发边界
（3×100,000 满额、第 4 笔拒绝）与北京时间跨月重置、cWBTC 冷却 / 地址滚动 / IP 滚动 /
全局滚动窗口、重启后仍可查询且额度占用保持、取消的 future 不留未决写事务、地址层 hash_type 校验。
时钟与请求来源均可注入（`FaucetState.now` 为可替换闭包，测试经 `ConnectInfo` 注入 IP；
`QuotaConfig` 可覆盖默认限额）。

新增发送器 5 项（`tests/sender.rs`）：两资产端到端到达 `confirmed`（含
`sha256(tx_hex)==tx_hash` 复核、公共响应不暴露 `source_ip`）；同资产 3 笔组成同一批共享哈希；
8 个并发 tick + 重复 tick 不重领申请、不重复占用输入、无孤儿成员；库存不足
（1 个 cWBTC 输入 vs 11 笔申请）时 10 笔成批、1 笔保留 `queued`；mock RPC 不确定时保留原哈希与占用、
下轮用同一字节重发。

## 给下一单的扩展点

- 发送器目前是内存态的最小保护；完整重启重播（按持久批次恢复在途交易）、故障注入矩阵、
  真实签名与链上广播属后续任务。
- `GET /api/claims/{id}` 的 `batch_status` 区分 `batched`（已持久未广播）与
  `broadcast`/`confirmed`，供前端展示等待组批/已广播/已上链。
- `pending_claims()`（`src/lib.rs`）仍是取件入口视图；`request_id` 幂等语义在发送器重试时
  同样适用：同一申请只会存在一行。
- 迁移目录 `migrations/`：后续表结构变更新增 `0003_*.sql` 即可，启动时自动应用。
- `0001_init.sql` 中 `lock_hash_type` 注释写作 `3=data2`，实际为 `0=data 1=type
  2=data1 4=data2`（3 为保留值）。SQLite 已应用迁移会校验 checksum，不能改 0001，
  更正说明记于此与 `0002_sender.sql` 头部。

## curl 演示（本地实跑记录）

```sh
# 启动（默认即启用模拟发送器）
cargo run -- --db /tmp/faucet-demo.db --addr 127.0.0.1:3210 \
  --sender-poll-ms 300 --sender-confirm-ms 600

# 3 笔 CKB 同资产申请 + 1 笔 cWBTC（本地同 IP 受 cWBTC 60 秒 IP 冷却限制，演示 1 笔）
for i in 1 2 3; do curl -s -X POST 127.0.0.1:3210/api/claims -H 'content-type: application/json' \
  -d "{\"asset\":\"ckb\",\"address\":\"ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz\",\"amount\":10000,\"request_id\":\"demo-ckb-$i\"}"; echo; done
# {"deduped":false,"id":1,"status":"queued"}  （id 2、3 同形）
curl -s -X POST 127.0.0.1:3210/api/claims -H 'content-type: application/json' \
  -d '{"asset":"cwbtc","address":"ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz","amount":100,"request_id":"demo-cwbtc-1"}'
# {"deduped":false,"id":4,"status":"queued"}

# 约 1 秒后：3 笔 CKB 已在同一批并广播，GET 返回同一交易哈希
sleep 1; curl -s 127.0.0.1:3210/api/claims/2
# {"address":"ckt1qyq...","amount":10000,"amount_base":10000,"asset":"ckb",
#  "batch_id":1,"batch_status":"broadcast","id":2,"request_id":"demo-ckb-2",
#  "status":"broadcast","tx_hash":"07d6d9b8dbb6c4f51b4be4384ee1a413ea6d4395f0a613a75d4f12bc77a38ff5"}
# （claim 1、3 的 batch_id/tx_hash 与 claim 2 完全相同；cWBTC 在 batch 2）

# 再等约 1 秒：整批 confirmed
sleep 2; curl -s 127.0.0.1:3210/api/claims/1
# {...,"batch_id":1,"batch_status":"confirmed","status":"confirmed","tx_hash":"07d6d9b8..."}

# 幂等重试对已确认申请仍然返回原记录
curl -s -X POST 127.0.0.1:3210/api/claims -H 'content-type: application/json' \
  -d '{"asset":"ckb","address":"ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz","amount":10000,"request_id":"demo-ckb-1"}'
# {"deduped":true,"id":1,"status":"confirmed"}
```

只接单模式：`cargo run -- --db /tmp/faucet-ns.db --addr 127.0.0.1:3211 --no-sender`，
申请提交后 `status` 恒为 `queued`、`tx_hash` 为 `null`，`batches` 表为空。
