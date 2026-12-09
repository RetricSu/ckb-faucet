# faucet — 本地接单服务（双资产申请 API + SQLite 队列）

对应 `docs/architecture.md` 第 3、4、6、7 节的第 2 阶段最小实现：只做**接单、查询、状态、额度占用**。
不做网页、签名、真实链上发送、旧 API 兼容和部署。请求来源一律取连接对端 IP，不信任转发头。

## 快速启动

```sh
cd faucet
cargo run -- --db faucet.db --addr 127.0.0.1:3000
# 或先用 cargo test 验证行为
```

## 接口

| 方法与路径 | 行为 |
| --- | --- |
| `POST /api/claims` | 提交 `{asset, address, amount, request_id}`；成功返回 `{id, status:"queued", deduped}` |
| `GET /api/claims/{id}` | 查询申请，返回资产、地址、金额（`amount` 为提交单位精确整数，`amount_base` 为库存单位）、状态、`request_id`、`source_ip`、`created_at` |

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

覆盖：双资产合法接单、同请求并发重试只写一行、同请求换参数冲突、CKB 月度额度并发边界
（3×100,000 满额、第 4 笔拒绝）与北京时间跨月重置、cWBTC 冷却 / 地址滚动 / IP 滚动 /
全局滚动窗口、重启后仍可查询且额度占用保持。时钟与请求来源均可注入
（`FaucetState.now` 为可替换闭包，测试经 `ConnectInfo` 注入 IP；`QuotaConfig` 可覆盖默认限额）。

## 给发送器下一单的扩展点

- `claims.status` 列：当前恒为 `queued`；批次领取、待广播、已上链等状态在同一列扩展，
  索引 `idx_claims_status (status, id)` 已就位。
- `pending_claims()`（`src/lib.rs`）：`status='queued' ORDER BY id`，即发送器的取件入口
  （最早入队优先，architecture §5）。
- `request_id` 幂等语义在发送器重试时同样适用：同一申请只会存在一行。
- 迁移目录 `migrations/`：下一单加 `batches` 表与 `claims.batch_id` 列时新增
  `0002_*.sql` 即可，启动时自动应用。

## curl 演示（本地实跑记录）

```sh
# 启动
cargo run -- --db /tmp/faucet-demo.db --addr 127.0.0.1:3210

curl -s -X POST 127.0.0.1:3210/api/claims -H 'content-type: application/json' \
  -d '{"asset":"ckb","address":"ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz","amount":10000,"request_id":"demo-ckb-1"}'
# {"deduped":false,"id":1,"status":"queued"}

curl -s 127.0.0.1:3210/api/claims/1
# {"address":"ckt1qyq...","amount":10000,"amount_base":10000,"asset":"ckb",...,"status":"queued"}

curl -s -X POST 127.0.0.1:3210/api/claims -H 'content-type: application/json' \
  -d '{"asset":"ckb",...,"amount":10000,"request_id":"demo-ckb-1"}'   # 重试
# {"deduped":true,"id":1,"status":"queued"}

curl -s -w ' HTTP %{http_code}\n' -X POST 127.0.0.1:3210/api/claims -H 'content-type: application/json' \
  -d '{"asset":"ckb",...,"amount":100000,"request_id":"demo-ckb-1"}'  # 换参数
# {"detail":"request conflict: ...","error":"request_conflict"} HTTP 409
```
