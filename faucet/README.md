# faucet — Pudge 双资产水龙头正式运行手册

对应 [docs/architecture.md](../docs/architecture.md) 第 3–7 节的正式服务实现：同源双资产领取页、申请 API、SQLite 额度占用与队列，以及真实 Pudge 批量发送器（原生 CKB + cWBTC）。默认 release 构建与容器镜像**只提供真实 Pudge 运行路径**，不包含本地模拟发送器；本地模拟、压测和 stub harness 见 [docs/development-and-testing.md](../docs/development-and-testing.md)。

> **当前状态：部署准备（deployment preparation）。** 真实 CKB 与 cWBTC 试发已完成（[CKB 证据](../evidence/task-b3e1e94651-real-ckb-batch.json)、[cWBTC 证据](../evidence/task-56da5fadf6-real-cwbtc-batch.json)、[验证报告](../docs/verification-faucet-cwbtc.md)），但生产部署、域名切流和线上热钱包操作尚未执行，需由部署方按本文档填写参数并另行授权。

## 1. 运行模式与启动 / 停发

服务通过同一组参数支持三种正式模式（`--real-ckb` / `FAUCET_REAL_CKB=true` 仍兼容接受，但默认即真实模式，无需再传）：

| 模式 | 启用方式 | 行为 |
| --- | --- | --- |
| **双资产真实发放**（`.env.example` 默认） | `COMPOSE_FILE=compose.yaml:compose.dual-asset.yaml`（或 `--real-cwbtc` / `FAUCET_REAL_CWBTC=true`）+ 两个独立 0600 密钥文件 | 同时接受 CKB 与 cWBTC 申请，按资产分别组批、签名并广播真实链上交易 |
| **仅 CKB 真实发放**（`compose.yaml` 基础文件） | `docker compose -f compose.yaml up -d`（或宿主机直跑不传 `--real-cwbtc`） | 仅需 `FAUCET_CKB_SECRET_FILE`，不依赖也不挂载 cWBTC 密钥；仅接受 CKB 申请，cWBTC 申请返回 `503 asset_unavailable`，页面将 cWBTC Tab 标为未开放并禁用提交 |
| **真实只接单 / 停发** | 任一实模式加 `--no-sender`（或 `FAUCET_NO_SENDER=true`） | 启动时仍校验节点门禁、密钥、钱包隔离与数据库模式并写入 `meta.sender_mode=pudge-ckb-real`，但不启动后台发送器；申请保持 `queued`，不构造或广播任何交易 |

**启动即失败（fail-closed）**：缺少显式 `--db` / `FAUCET_DB`、缺少密钥文件路径、密钥权限非 0600、地址与私钥推导不符、两个热钱包 lock 相同、节点非 Pudge 或创世哈希不符、数据库为旧 mock 库或外来非空库时，进程打印明确错误并以退出码 `1` 退出，绝不回退启动 mock，也不会把真实发放接到未核实的库上。

## 2. Docker Compose 快速启动（部署方填写项）

前置：Docker Engine / Docker Desktop（BuildKit + Compose v2）、两个不同的 Pudge 热钱包 0600 JSON 密钥文件、可用的 Pudge RPC/索引器（默认公网 `https://testnet.ckb.dev`）。拉取 GHCR 正式镜像需该版本已按 [GHCR 接入指南](../docs/pudge-release-ghcr.md) 发布；镜像尚未推送前请直接使用下方的源码构建方式。

```sh
cd faucet
cp .env.example .env
docker compose pull                     # 拉取默认正式镜像 ghcr.io/retricsu/ckb-faucet:v0.1.1
```

若需从本地源码构建，显式叠加 `compose.build.yaml`：`docker compose -f compose.yaml -f compose.build.yaml build`（双资产再加 `-f compose.dual-asset.yaml`）。

首发打包、多架构推送 GHCR、包可见性设置与部署回滚详见 **[Pudge 正式镜像发布与 GHCR 接入指南](../docs/pudge-release-ghcr.md)**。

**部署方必须填写 / 核对的值**（`.env` 已 gitignore，绝不放私钥明文）：

| 变量 | 是否必填 | 说明 |
| --- | --- | --- |
| `FAUCET_CKB_SECRET_FILE` | **必填** | 原生 CKB 热钱包 JSON 的宿主绝对路径，权限 `0600` |
| `FAUCET_CWBTC_SECRET_FILE` | 双资产**必填**（CKB-only 不需要） | 专用 cWBTC 热钱包 JSON 的宿主绝对路径，权限 `0600`，推导 lock 必须与 CKB 不同 |
| `COMPOSE_FILE` | 否 | `.env.example` 默认 `compose.yaml:compose.dual-asset.yaml`；仅 CKB 时改为 `compose.yaml` 或直接在 CLI 传 `-f compose.yaml` |
| `FAUCET_IMAGE` | 否 | 默认 `ghcr.io/retricsu/ckb-faucet:v0.1.1`；生产切流建议钉死为 `ghcr.io/retricsu/ckb-faucet@sha256:<digest>` |
| `FAUCET_REAL_CWBTC` | 否 | 基础 `compose.yaml` 默认 `false`，双资产 overlay 默认 `true` |
| `FAUCET_NO_SENDER` | 否（默认 `false`） | `true` 切换为真实只接单/停发模式 |
| `FAUCET_PUDGE_RPC` / `FAUCET_PUDGE_INDEXER` | 否 | 默认 `https://testnet.ckb.dev` 与 `/indexer`；启动与每次广播前均校验 `chain=ckb_testnet` 与钉死创世哈希 |
| `FAUCET_PORT` / `FAUCET_VOLUME_NAME` | 否 | 默认 `127.0.0.1:3000` 与命名卷 `pudge-faucet-data` |
| `FAUCET_RUN_USER` | 否（默认 `10001:10001`） | 原生 Linux 下需将两个 0600 密钥文件 `chown 10001:10001`，使非 root 容器用户可读（不要放宽为 0644） |

密钥文件格式（两个文件各自独立，权限 `0600`）：

```json
{"private_key": "0x<64-hex>", "address": "ckt1<对应地址>"}
```

```sh
docker compose up -d --no-build          # 使用拉取的 GHCR 镜像；源码构建双资产用 docker compose -f compose.yaml -f compose.build.yaml -f compose.dual-asset.yaml up --build -d
docker compose logs -f faucet            # 确认输出 REAL Pudge CKB + cWBTC sender enabled 与两个公开地址
curl -fsS http://127.0.0.1:3000/healthz
curl -fsS http://127.0.0.1:3000/api/config
```

**仅 CKB + 只接单/停发（不配置 cWBTC 密钥）**：将 `.env` 中 `COMPOSE_FILE` 改为 `compose.yaml`（或保持 `FAUCET_REAL_CWBTC` 未设置/注释掉），然后：

```sh
cd faucet
FAUCET_REAL_CWBTC=false FAUCET_NO_SENDER=true docker compose -f compose.yaml up -d --no-build
curl -fsS http://127.0.0.1:3000/api/config   # {"mode":"pudge-real","assets":["ckb"],...}
```

若 `.env` 中曾显式写入 `FAUCET_REAL_CWBTC=true`，仅改 `-f compose.yaml` 会因未挂载 cWBTC 密钥而拒绝启动（fail-closed）；请同步改为 `false` 或保持该变量未设置。

双资产 overlay（`compose.yaml` + `compose.dual-asset.yaml`）在未设置 `FAUCET_CWBTC_SECRET_FILE` 时会在 Compose 插值阶段直接报错退出；仅 CKB 基础文件只挂载 `/run/secrets/ckb-hot.json`。

**停发与停止**：
- 暂停发币但继续接单：`FAUCET_NO_SENDER=true docker compose up -d`（同一专用库重启即识别为实模式，不会误判为外来库）。
- 停止服务：`docker compose stop faucet`（默认 `stop_grace_period: 30s`；命名卷保留）。**不要执行 `docker compose down -v`**，除非已确认不再需要该卷内的申请、在途批次与输入占用记录。

## 3. 本地二进制启动（宿主机直跑）

```sh
cd faucet
# 双资产真实发放
cargo run --release --locked -- \
  --real-cwbtc --db /var/lib/faucet/pudge-dual.db --addr 127.0.0.1:3000 \
  --pudge-secrets /secure/path/ckb-hot.json \
  --pudge-cwbtc-secrets /secure/path/cwbtc-hot.json

# 仅 CKB 真实发放 / 真实只接单（去掉 --real-cwbtc 或加 --no-sender）
cargo run --release --locked -- --no-sender \
  --db /var/lib/faucet/pudge-ckb.db --addr 127.0.0.1:3000 \
  --pudge-secrets /secure/path/ckb-hot.json
```

宿主机直跑要求密钥文件 `chmod 600`（组/其他位必须为 0）。`./faucet --help` 只列出正式实模式参数。

## 4. 持久 SQLite 卷、迁移先行与单发送器约束

- **持久化**：容器内数据库固定为 `/var/lib/faucet/pudge-dual.db`，挂载命名卷 `pudge-faucet-data`；WAL + `synchronous=FULL` + `busy_timeout(5s)`。`input_occupancies` 主键是防止同一 outpoint 被两批双花的最后防线。
- **迁移先行与多实例启动**：`connect()` 启动时自动执行 `sqlx::migrate!("./migrations")`。多进程同库启动时（见 [吞吐实测](../docs/pudge-concurrency-throughput-benchmark.md)），**先启动一个实例完成建库/迁移并健康检查，再启动其余只接单副本**，避免空库并发迁移竞态。已应用迁移（`0001`–`0004`）绝不修改或重算 checksum；新表结构只追加新序号迁移。
- **旧 mock 库拒绝混用**：`meta.sender_mode` 标记互斥；无标记但含 `mock_inputs` 行或已有申请/批次行的旧库，在实模式启动时直接报错退出。运维切换前请使用全新专用库，不要复用历史 mock `faucet.db`。
- **单发送器约束**：同一 SQLite 库同一时刻只允许 **1 个**启用发送器的进程。可以在同一主机运行多个 `--no-sender` 接单实例 + 1 个发送实例共享同一库；**禁止**跨主机共享网络盘 SQLite 或启动第二个发送器。

## 5. 端口与全部配置项

| 环境变量 | 对应 CLI 参数 | 默认 / 说明 |
| --- | --- | --- |
| `FAUCET_DB` | `--db` | `faucet.db`，但**实模式必须显式指定专用库** |
| `FAUCET_ADDR` | `--addr` | `127.0.0.1:3000`；容器内设为 `0.0.0.0:3000` |
| `FAUCET_NO_SENDER` | `--no-sender` | `false`；`true`/`1` 为真实只接单/停发 |
| `FAUCET_REAL_CKB` | `--real-ckb` | 正式构建恒为真实模式；`true` 仅作兼容，`false` 会报错退出 |
| `FAUCET_REAL_CWBTC` | `--real-cwbtc` | `false`；`true` 开启双资产实模式（基础 `compose.yaml` 默认 `false`，双资产 overlay 默认 `true`） |
| `FAUCET_PUDGE_SECRETS` / `FAUCET_PUDGE_CWBTC_SECRETS` | `--pudge-secrets` / `--pudge-cwbtc-secrets` | 挂载的 0600 JSON 密钥文件路径；私钥绝不从环境变量读取 |
| `FAUCET_PUDGE_RPC` / `FAUCET_PUDGE_INDEXER` | `--pudge-rpc` / `--pudge-indexer` | `https://testnet.ckb.dev` 与 `/indexer` |
| `FAUCET_PUDGE_MAX_FEE_CKB` / `FAUCET_PUDGE_CWBTC_MAX_FEE_CKB` | `--pudge-max-fee-ckb` / `--pudge-cwbtc-max-fee-ckb` | `0.01`；每批手续费硬上限（CKB，最多 8 位小数），超限拒绝构造 |
| `FAUCET_PUDGE_CONFIRMATIONS` | `--pudge-confirmations` | `4`（最小钳制为 1）；输入所需最小确认深度 |
| `FAUCET_SENDER_MAX_RECIPIENTS` | `--sender-max-recipients` | `100`；每批每资产最多收款人数 |
| `FAUCET_SENDER_POLL_MS` | `--sender-poll-ms` | 未显式设置时实模式默认 `10000` ms（10 秒） |

优先级：**CLI 参数 > 环境变量 > 默认值**（`src/config.rs`）。

## 6. 健康检查、验证与运维入口

- **健康检查**：`GET /healthz` 仅返回固定 `200 {"status":"ok"}`（liveness），不查 SQLite/钱包/节点、不触发发放、不暴露库存。`/api/config` 返回 `mode`（`pudge-real`）、`network`（`ckb_testnet`）、`assets`（`["ckb","cwbtc"]` 或 `["ckb"]`）与 `explorer`。**当前未实现 readiness 探针**：进程 healthy 不代表热钱包有余额或节点同步完成，可发状态请结合日志、浏览器状态轨与库存盘点判断。
- **只读库存盘点与人工补仓**：值班直接执行步骤见 [双资产人工补仓值班 Runbook](../docs/dual-asset-replenishment-runbook.md)；字段与选币口径见 [库存盘点与人工补仓操作稿](../docs/inventory-and-manual-replenishment.md)。只读 CLI（不建库、不迁移、不写库，默认仅允许 loopback RPC）：

  ```sh
  cargo run --offline --locked --example inventory_snapshot -- \
    --db /path/to/pudge-dual.db --asset all \
    --secrets /path/to/ckb-hot.json --cwbtc-secrets /path/to/cwbtc-hot.json \
    --rpc http://127.0.0.1:18114 --indexer http://127.0.0.1:18114
  ```

- **离线验证**：`bash scripts/verify-container-dual-asset.sh`（容器）、`bash scripts/verify-inventory-replenishment.sh`（补仓演练）、`npm run check:real`（正式页面浏览器回归），详见 [开发测试指南](../docs/development-and-testing.md)。

## 7. 已知边界与人工处置

- **安全边界**：容器默认仅绑定 loopback，未内置 TLS、访问鉴权或限流 WAF；对外发布须在 ingress/反向代理层终止 TLS 并配置访问控制。不信任 `X-Forwarded-For` 等转发头，额度按连接对端 IP 计算。
- **终态拒绝批次的输入占用**：被节点明确拒绝/输入冲突的批次保留 `rejected_at`、原因、原哈希、原字节与 `input_occupancies`，成员标记 `failed` 且绝不重新组批。**不能**仅凭单个节点查无就删除占用；本仓库不提供自动释放 SQL。只有在人工完成以下全部核查后，才可由运维在受控会话中个案释放（释放前先把核查证据写入批次 `last_rpc_outcome`）：
  1. 不止一个独立节点/浏览器按哈希查无，且交易已过合理重组窗口；
  2. 该批每个输入 `get_live_cell` 仍返回 `live` 且仍属本热钱包（未被任何交易花掉）；
  3. 钱包流水核对无对应付款记录。
  任何一条不满足（已上链或输入已花掉）都禁止释放；详见 [人工补仓值班 Runbook](../docs/dual-asset-replenishment-runbook.md) 的停手路径与 [库存盘点操作稿](../docs/inventory-and-manual-replenishment.md)。
- **库存不足与找零**：余额不足时申请保留 `queued` 并等待同热钱包补仓；找零回到本钱包后同样需满足确认深度才会被选中。程序不自动跨钱包调拨或补充热钱包。
- **重播与超时**：发送器先持久化签名交易再广播；状态超时（`Unclear`）只记录证据并保持原状态，只有节点明确查无（`NotFound`）才按退避（30s 起、封顶 900s、上限 50 次）重播**同一份存库字节**。
- **cWBTC 收款地址**：只接受标准 Pudge `secp256k1-blake160` sighash 锁（正确 code_hash、`hash_type=type`、20 字节 args，legacy 短地址与 CKB2021 全地址等价）；CKB 另接受 full-data / full-type 编码，拒绝主网与 multisig / ACP 短索引。
- **旧 API 兼容**：`GET /api/claims/{id}`、`POST /api/claims`、`GET /api/config`、`GET /healthz` 已实现；旧站 `/claim_events` 等历史路由兼容不在本版范围内（见 [架构 §3](../docs/architecture.md)）。

## 8. 接口、额度与发送器状态机

| 方法与路径 | 行为 |
| --- | --- |
| `POST /api/claims` | 提交 `{asset, address, amount, request_id}`；成功返回 `{id, status:"queued", deduped}` |
| `GET /api/claims/{id}` | 查询申请，返回资产、地址、金额（`amount` 为提交单位精确整数，`amount_base` 为库存单位）、状态、`request_id`、`created_at`；已分批时附 `batch_id`、`tx_hash`、`batch_status`（同批成员共享同一哈希）；终态拒绝为 `batch_status:"rejected"` + `rejection_reason` |
| `GET /api/config` | 返回 `mode`、`network`、`explorer`、`assets` |
| `GET /healthz` | 进程在线探针：固定 `200 {"status":"ok"}`，不访问数据库或节点 |

- **幂等与冲突**：`request_id` 全局唯一；相同 `request_id` + 相同规范化参数返回原记录（`deduped:true`，不重复占额度）；参数不同返回 `409 request_conflict`。收款身份为规范化 lock script（legacy 短地址与 CKB2021 全地址共享额度）。
- **错误码**：`400 invalid_request`、`409 request_conflict`、`429 quota_exceeded`、`503 asset_unavailable`、`404 not_found`。公共响应不返回 `source_ip`。

**默认额度**（[架构 §3](../docs/architecture.md)，接单即占额度，幂等重试不重复占用）：

| | CKB | cWBTC |
| --- | --- | --- |
| 单次金额 | 10,000 / 100,000 / 300,000 CKB | 固定 100 cWBTC（`amount_base = 10,000,000,000`） |
| 地址限额 | 自然月 300,000 CKB（Asia/Shanghai，UTC+8） | 冷却 10 分钟；滚动 24h 3 笔 |
| IP 限额 | 滚动 24h 600,000 CKB | 冷却 60 秒；滚动 24h 30 笔 |
| 全局 | — | 滚动 24h 200 笔 |

**发送器语义**（[架构 §5/§6](../docs/architecture.md)）：
1. 每轮每资产取 `status='queued' ORDER BY id LIMIT <上限>`，在 SQLite 写事务**之外**完成选币、构造与签名（原生 CKB 用 RFC 0026 sighash-all，费用 = 重量费 + 1000 shannons 余量且不超过上限；cWBTC 用 `SudtTransactionBuilder` 并签后复核代币守恒、双找零与容量）。
2. 短写事务 `BEGIN IMMEDIATE`：建批次 → 原子领取仍为 `queued` 的申请（行数不符即整批回滚）→ 写入 `input_occupancies`。
3. 持久化后才调用节点 RPC：接受后推进 `broadcast`；达到确认门槛推进 `confirmed`；重启时按持久化哈希先对账（已确认/已接受直接采纳，明确拒绝二次核验后终止，明确查无才退避重播原字节，超时保持原状）。
4. 原生 CKB 与 cWBTC 热钱包严格隔离：cWBTC 引擎只从专用 cWBTC 钱包的已确认、未占用、经 `get_live_cell` 复核的代币 cell 与普通 CKB cell 取输入。
