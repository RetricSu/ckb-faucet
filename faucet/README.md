# faucet — GHCR 部署与运维手册

GHCR 镜像提供真实 Pudge 领取页面、申请 API 和批量发送器。本地开发请从[原生启动说明](../README.md#2-本地开发原生启动)开始。已记录的链上试发见[双资产验证报告](../docs/verification-faucet-cwbtc.md)。

## 1. 运行模式与启动 / 停发

服务通过同一组参数支持三种正式模式（`--real-ckb` / `FAUCET_REAL_CKB=true` 仍兼容接受，但默认即真实模式，无需再传）：

| 模式 | 启用方式 | 行为 |
| --- | --- | --- |
| **双资产真实发放**（`.env.example` 默认） | `COMPOSE_FILE=compose.yaml:compose.dual-asset.yaml`（或 `--real-cwbtc` / `FAUCET_REAL_CWBTC=true`）+ 两个独立 0600 密钥文件 | 同时接受 CKB 与 cWBTC 申请，按资产分别组批、签名并广播真实链上交易 |
| **仅 CKB 真实发放**（`compose.yaml` 基础文件） | `docker compose -f compose.yaml up -d`（或宿主机直跑不传 `--real-cwbtc`） | 仅需 `FAUCET_CKB_SECRET_FILE`，不依赖也不挂载 cWBTC 密钥；仅接受 CKB 申请，cWBTC 申请返回 `503 asset_unavailable`，页面将 cWBTC Tab 标为未开放并禁用提交 |
| **真实只接单 / 停发** | 任一实模式加 `--no-sender`（或 `FAUCET_NO_SENDER=true`） | 启动时仍校验节点门禁、密钥、钱包隔离与数据库模式并写入 `meta.sender_mode=pudge-ckb-real`，但不启动后台发送器；申请保持 `queued`，不构造或广播任何交易 |

**启动即失败（fail-closed）**：缺少显式 `--db` / `FAUCET_DB`、缺少密钥文件路径、密钥权限非 0600、地址与私钥推导不符、两个热钱包 lock 相同、节点非 Pudge 或创世哈希不符、数据库为旧 mock 库或外来非空库时，进程打印明确错误并以退出码 `1` 退出，绝不回退启动 mock，也不会把真实发放接到未核实的库上。

## 2. 拉取 GHCR 镜像并启动

Kubernetes 部署参照 [Kubernetes 接入指南](../docs/kubernetes-deployment.md)。

在 `faucet/` 目录运行 Compose。部署机需安装 Docker Engine / Docker Desktop（含 Compose v2），能访问 Pudge RPC 和索引器，并持有对应资产的热钱包文件。从 `.env.example` 创建 `.env`，完成下表配置后再拉取。现有部署沿用原有 `.env`。私有包登录、镜像发布和 digest 获取见 [GHCR 发布与接入指南](../docs/pudge-release-ghcr.md)。

**部署方必须填写 / 核对的值**（`.env` 已 gitignore，绝不放私钥明文）：

| 变量 | 是否必填 | 说明 |
| --- | --- | --- |
| `FAUCET_CKB_SECRET_FILE` | **必填** | 原生 CKB 热钱包 JSON 的宿主绝对路径，权限 `0600` |
| `FAUCET_CWBTC_SECRET_FILE` | 双资产**必填**（CKB-only 不需要） | 专用 cWBTC 热钱包 JSON 的宿主绝对路径，权限 `0600`，推导 lock 必须与 CKB 不同 |
| `COMPOSE_FILE` | 否 | `.env.example` 默认 `compose.yaml:compose.dual-asset.yaml`；仅 CKB 时改为 `compose.yaml` 或直接在 CLI 传 `-f compose.yaml` |
| `FAUCET_IMAGE` | 否 | 默认 `ghcr.io/ckb-devrel/ckb-faucet:v0.1.10`；生产切流建议钉死为 `ghcr.io/ckb-devrel/ckb-faucet@sha256:<digest>` |
| `FAUCET_REAL_CWBTC` | 否 | 基础 `compose.yaml` 默认 `false`，双资产 overlay 默认 `true` |
| `FAUCET_NO_SENDER` | 否（默认 `false`） | `true` 切换为真实只接单/停发模式 |
| `FAUCET_PUDGE_RPC` / `FAUCET_PUDGE_INDEXER` | 否 | 默认 `https://testnet.ckb.dev` 与 `/indexer`；启动与每次广播前均校验 `chain=ckb_testnet` 与钉死创世哈希 |
| `FAUCET_PORT` / `FAUCET_VOLUME_NAME` | 否 | 默认 `127.0.0.1:3000` 与命名卷 `pudge-faucet-data` |
| `FAUCET_RUN_USER` | 否（默认 `10001:10001`） | 原生 Linux 上，将已挂载的 0600 密钥文件所有权设为容器运行 UID/GID（默认 `10001:10001`） |

启用发放前，确认 CKB 钱包有可用 CKB，cWBTC 钱包有可用代币及用于输出容量和手续费的 CKB。双资产模式使用两个独立的钱包文件，权限均为 `0600`。文件格式如下。

```json
{"private_key": "0x<64-hex>", "address": "ckt1<对应地址>"}
```

`address` 字段名必须写在 JSON 里，其值填与该私钥对应的钱包地址即可：旧版短地址（`ckt1qy…`）和 CKB2021 长地址（`ckt1qz…`）都接受；把值设为 `""` 则只按私钥推导（省略 `"address"` 这个字段名会报 JSON 解析错误）。校验按锁脚本比对，服务日志与运维工具输出的钱包地址统一为 CKB2021 长地址，链上钱包和余额不变。`faucet-ops` 各命令的 `--secrets` 也使用同一格式与 `0600` 权限要求（详见 [`docs/faucet-ops-cli.md`](../docs/faucet-ops-cli.md)）。

```sh
docker compose pull && docker compose up -d --no-build
docker compose logs --tail=50 faucet
curl -fsS http://127.0.0.1:3000/healthz
curl -fsS http://127.0.0.1:3000/api/config
```

**仅 CKB + 只接单/停发**：可在 `.env` 中持久设置 `COMPOSE_FILE=compose.yaml`、`FAUCET_REAL_CWBTC=false` 和 `FAUCET_NO_SENDER=true` 后执行上述拉取与启动，也可以在当前命令显式指定。

```sh
cd faucet
docker compose -f compose.yaml pull && \
  FAUCET_REAL_CWBTC=false FAUCET_NO_SENDER=true docker compose -f compose.yaml up -d --no-build
curl -fsS http://127.0.0.1:3000/api/config   # {"mode":"pudge-real","assets":["ckb"],...}
```

若 `.env` 中曾显式写入 `FAUCET_REAL_CWBTC=true`，仅改 `-f compose.yaml` 会因未挂载 cWBTC 密钥而拒绝启动（fail-closed）；请同步改为 `false` 或保持该变量未设置。

双资产 overlay（`compose.yaml` + `compose.dual-asset.yaml`）在未设置 `FAUCET_CWBTC_SECRET_FILE` 时会在 Compose 插值阶段直接报错退出；仅 CKB 基础文件只挂载 `/run/secrets/ckb-hot.json`。

**停发与停止**：
- 暂停发币但继续接单：在 `.env` 中设置 `FAUCET_NO_SENDER=true`，按当前资产模式的 Compose 文件组合执行 `docker compose up -d --no-build`。恢复发放时改回 `false` 并重新执行。
- 停止服务：`docker compose stop faucet`（默认 `stop_grace_period: 30s`；命名卷保留）。**不要执行 `docker compose down -v`**，除非已确认不再需要该卷内的申请、在途批次与输入占用记录。

## 3. 升级与回滚

升级时记录当前镜像 digest，备份 SQLite 并核对迁移兼容性，再更新 `.env` 里的 `FAUCET_IMAGE`。沿用原项目、资产配置和命名卷，执行 `docker compose pull && docker compose up -d --no-build`，然后复查健康、配置和日志。回滚前确认旧镜像与现有库兼容。备份与恢复步骤见 [GHCR 升级与回滚](../docs/pudge-release-ghcr.md#6-升级与回滚)。

## 4. 持久 SQLite 卷、迁移先行与单发送器约束

- **持久化与连接池**：容器内数据库固定为 `/var/lib/faucet/pudge-dual.db`，挂载命名卷 `pudge-faucet-data`；WAL + `synchronous=FULL` + `busy_timeout(5s)`；SQLite 连接池沿用 sqlx 默认（`max_connections=10`、`acquire_timeout=30s`）——写者由 `BEGIN IMMEDIATE` 串行，增大池子反而会放更多连接同时阻塞在单写锁上、在慢盘高并发扇出时加剧超时，因此保持经 200 并发扇出测试验证的默认参数。`input_occupancies` 主键是防止同一 outpoint 被两批双花的最后防线（含已确认批次在内的全部占用记录都会保留用于选币排除，防索引滞后/重组重花）。
- **sighash cell dep 钉死常量（不拉创世块、不写缓存文件）**：sighash `cell_dep` 是由钉死的 `PUDGE_GENESIS_HASH` 唯一决定的固定常量（`0xf8de3bb47d055cdf460d93a2a6e1b05f7432f9777c8c474abf4eec1d4aee5d37` / index `0` / `dep_group`）。每次启动及每次广播前仍实时调用 `verify_network` 校验节点 `chain == ckb_testnet` 与创世哈希（仅 `get_blockchain_info` + `get_block_hash(0)`），但**不再下载约 2.3 MB 创世块**，也不再创建或写入 `<FAUCET_DB>.pudge-cell-dep.json` 缓存文件。从旧版升级后，持久卷上遗留的 `.pudge-cell-dep.json` 会被完全忽略，可择机手工删除。
- **优雅停机（只排空 HTTP，sender 不做排空、依赖重启对账）**：进程监听 `SIGINT`/`SIGTERM`（如 `docker compose stop`），收到信号后停止接新连接并让在途短 HTTP 请求收尾，HTTP 排空完成后 `main` 返回、正常退出码为 `0`（配合默认 `stop_grace_period: 30s`）。**后台 `sender` 任务不做排空**：runtime 退出时 `sender` 会被直接取消，取消点可能恰好落在“交易已发给节点、但 `mark_broadcast` 尚未落库”的窗口——这与刻意不做 `tick()` timeout 强杀针对的是同一类在途窗口，区别在于停机后进程本来就要重启。安全性由重启后的 `reconcile` 对账兜底：批次已先落库签名交易与原哈希（`persist before broadcast`），重启后按**持久化原哈希**查节点，若已被节点接受/上链则直接认领 `broadcast`/`confirmed`（不重发），只有节点明确查无才按原字节与退避重播。因此不会双付，但**停机时刻不保证在途广播已完成落库记账**（下次启动的首轮 reconcile 完成前，`batched` 批次的展示状态可能短暂滞后）。若后续希望“只在两次 tick 之间退出且 `await` sender 结束后再退 `main`”，可再单独引入 `CancellationToken` 优化。
- **迁移先行与多实例启动**：`connect()` 启动时自动执行 `sqlx::migrate!("./migrations")`。多进程同库启动时（见 [吞吐实测](../docs/pudge-concurrency-throughput-benchmark.md)），**先启动一个实例完成建库/迁移并健康检查，再启动其余只接单副本**，避免空库并发迁移竞态。已应用迁移（`0001`–`0004`）绝不修改或重算 checksum；新表结构只追加新序号迁移。
- **旧 mock 库拒绝混用**：`meta.sender_mode` 标记互斥；无标记但含 `mock_inputs` 行或已有申请/批次行的旧库，在实模式启动时直接报错退出。运维切换前请使用全新专用库，不要复用历史 mock `faucet.db`。
- **单发送器约束**：同一 SQLite 库同一时刻只允许 **1 个**启用发送器的进程。可以在同一主机运行多个 `--no-sender` 接单实例 + 1 个发送实例共享同一库；**禁止**跨主机共享网络盘 SQLite 或启动第二个发送器。

## 5. 端口与全部配置项

| 环境变量 | 对应 CLI 参数 | 默认 / 说明 |
| --- | --- | --- |
| `FAUCET_DB` | `--db` | `faucet.db`，但**实模式必须显式指定专用库** |
| `FAUCET_TRUSTED_PROXY_HOPS` | `--trusted-proxy-hops` | 默认 `0`，按 TCP 对端计额。仅在固定代理链中启用，见下文 |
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
| `RUST_LOG` | — | 默认 `faucet=info`；支持 `tracing` 过滤语法（如 `faucet=debug` 可额外输出 `/healthz` 与轮询路径访问日志、4xx 拒绝详细原因） |

优先级：**CLI 参数 > 环境变量 > 默认值**（`src/config.rs`）。

### 固定反向代理链下的 IP 额度

默认 `FAUCET_TRUSTED_PROXY_HOPS=0`。启用前，必须保证所有领取请求都经过相同数量的可信代理，每层将其直接对端 IP 追加到 `X-Forwarded-For`。层数本身无法验证代理身份（程序不校验 `peer` 是否为代理网段）。若存在更短的访问路径，客户端可能伪造计额 IP。

例如用户 → Cloudflare → ALB → Faucet，先验证 Cloudflare 回源身份，禁止绕过 Cloudflare 直连 ALB，并限制 Faucet 仅接受来自 ALB 的业务流量。确认 ALB 使用 `append` 后，可配置 `FAUCET_TRUSTED_PROXY_HOPS=2`。对于 `X-Forwarded-For: 203.0.113.9, 192.0.2.10`，程序从右数第二项，按 `203.0.113.9` 计额。更左侧的内容不参与计额。单层代理追加客户端地址时设为 `1`。

若只有一层 nginx 直接面向客户端，可直接使用仓库附带的 [`deploy/nginx.conf.example`](deploy/nginx.conf.example)：它在边缘**覆盖**（而非追加）`X-Forwarded-For: $remote_addr`，丢弃客户端自带 XFF，并把单 IP 限流 + **全局兜底限流/连接数上限**（防止 IPv6 `/64` 轮换绕过 nginx 原生 `$binary_remote_addr` 128 位地址 key）、`/api/stats` 公网拒绝和慢连接超时都放在入口层完成；此时设置 `FAUCET_TRUSTED_PROXY_HOPS=1`，并用宿主机防火墙确保外部只能访问 nginx、不能直连容器/宿主机后端端口。全局兜底速率默认值在样例注释中说明，可按预期活动规模与磁盘写入能力调参。

**IPv6 按 `/64` 计额**：IP 限额（以及写入 `claims.source_ip` 的值）对 IPv6 统一归一到 `/64` 前缀网络地址（如 `2001:db8:1:2::`），防止一个 `/64` 轮换 IPv6 后缀绕过单 IP 冷却和 24h 限额，同时也减少精确 IP 留存；IPv4 仍按规范单地址计额与存储（IPv4-mapped IPv6 会先归一为 IPv4）。历史已存 IPv6 完整地址行不改写。

- **上线过渡说明（一次性 24h 窗口重置）**：由于历史行存的是完整 IPv6 地址、新计额 key 是 `/64` 前缀字符串，`source_ip = ?` 无法把历史完整地址行匹配到新 `/64` key。因此从旧版升级到本版的**上线后 24 小时内**（对 cWBTC 60s 冷却则是升级后最多 60 秒过渡，CKB 24h IP 额度是升级后最多 24h 滚动窗口过渡），每个 IPv6 来源在升级前累计的 IP 维度用量/冷却不会被计入新 key——**相当于 IPv6 的 IP 维度额度和冷却在上线时重置一次**（IPv4 历史行仍是同一字符串，不受影响）。地址维度的月限/冷却按 lock script 计额，**不受 IP key 切换影响**。
- **残余风险（`/64` 不是万能的）**：`/64` 聚合只能挡住同一个 `/64` 内的后缀轮换。若攻击者持有更大的 IPv6 前缀（例如 `/56` 或 `/48`），仍可轮换出 256 到 65,536 个不同的 `/64` 桶绕过 IP 限额。这部分残余风险主要靠入口 nginx 的**全局兜底限流/连接数上限**（见 `deploy/nginx.conf.example`）与**地址维度额度**（单地址月限/冷却）收敛，必要时再叠加产品侧的全局 24h 上限策略。

仅 `POST /api/claims` 解析该头。启用后，缺失、重复、层数不足或所需地址格式错误均返回 HTTP 400，且不写入申请。支持 IPv4、IPv6 以及带端口的 `IPv4:port` 和 `[IPv6]:port`。切换策略不会重写历史申请的 IP。

## 6. 健康检查、验证与运维入口

- 在已配置的部署目录执行 `docker compose run --rm faucet-ops cells --secrets /run/secrets/ckb-hot.json` 只读盘点。外部出资钱包一笔多输出补仓/预拆备货用 `replenish`（`--asset ckb` 补普通 CKB，`--asset cwbtc --count N --token-amount T --cell-capacity C` 补 Pudge cWBTC 代币 cell；均无需暂停发送器、不读热钱包私钥）；热钱包原地拆分、回收和其重播前先阅读 [faucet-ops 维护步骤](../docs/faucet-ops-cli.md)。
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

- **安全边界**：容器默认仅绑定 loopback（`127.0.0.1`），非 root 运行、`cap_drop: ALL`、`no-new-privileges`；Compose 已内置 `json-file` 日志轮转（`max-size: 50m`、`max-file: 3`），单容器日志上限约 150 MB。服务自身提供 16 KiB 申请体上限、安全响应头、动态 API `no-store` 与低噪声日志，但**未内置 TLS、访问鉴权或按 IP 的请求速率限制**：公网发布须在 ingress/反向代理层终止 TLS 并配置限流（可直接参考 [`deploy/nginx.conf.example`](deploy/nginx.conf.example)），并用防火墙阻止绕过 ingress 直连后端端口。默认忽略转发头，按连接对端 IP 计额。
- **访问日志策略**：5xx 记 `error`；非低噪声路径 4xx（含 400/404/409/429）只记**单行 `info`** 访问日志（字段长度受限）；`/api/claims` 校验失败、配额拒绝与 XFF 错误的详细原因降为 `debug`（排障时设 `RUST_LOG=faucet=debug` 可见）。`/healthz`、`/api/stats`、`/api/claims/history`、`/api/claims/{id}` 与静态资源归为低噪声路径，仅 `debug` 输出；正常受理申请仍保留一条 `info` 级 `claim accepted` 审计日志。避免扫描器或超额洪峰刷爆磁盘，同时日志也不替代轮转。
- **终态拒绝批次的输入占用**：被节点明确拒绝/输入冲突的批次保留 `rejected_at`、原因、原哈希、原字节与 `input_occupancies`，成员标记 `failed` 且绝不重新组批。**不能**仅凭单个节点查无就删除占用；本仓库不提供自动释放 SQL。只有在人工完成以下全部核查后，才可由运维在受控会话中个案释放（释放前先把核查证据写入批次 `last_rpc_outcome`）：
  1. 不止一个独立节点/浏览器按哈希查无，且交易已过合理重组窗口；
  2. 该批每个输入 `get_live_cell` 仍返回 `live` 且仍属本热钱包（未被任何交易花掉）；
  3. 钱包流水核对无对应付款记录。
  任何一条不满足（已上链或输入已花掉）都禁止释放；详见 [人工补仓值班 Runbook](../docs/dual-asset-replenishment-runbook.md) 的停手路径与 [库存盘点操作稿](../docs/inventory-and-manual-replenishment.md)。
- **库存不足与找零**：余额不足时申请保留 `queued` 并等待同热钱包补仓；找零回到本钱包后同样需满足确认深度才会被选中。程序不自动跨钱包调拨或补充热钱包。
- **重播与超时**：发送器先持久化签名交易再广播；状态超时（`Unclear`）只记录证据并保持原状态，只有节点明确查无（`NotFound`）才按退避（30s 起、封顶 900s、上限 50 次）重播**同一份存库字节**。
- **cWBTC 收款地址**：只接受标准 Pudge `secp256k1-blake160` sighash 锁（正确 code_hash、`hash_type=type`、20 字节 args，legacy 短地址与 CKB2021 全地址等价）；CKB 另接受 full-data / full-type 编码，拒绝主网与 multisig / ACP 短索引。
- **旧版 offckb**：`POST /claim_events` 返回 HTTP `410 Gone` 和 JSON 错误 `legacy_api_retired`，`detail` 提示升级到支持新版水龙头 API 的 offckb。该路由不会创建领取申请。offckb 0.5.1 遇到此响应时只显示 HTTP 状态码和请求 URL，可直接检查 JSON 响应查看完整提示。

## 8. 接口、额度与发送器状态机

| 方法与路径 | 行为 |
| --- | --- |
| `POST /api/claims` | 提交 `{asset, address, amount, request_id}`（请求体上限 16 KiB，超出返回 413）；成功返回 `{id, status:"queued", deduped}` |
| `GET /api/claims/{id}` | 查询申请，返回资产、地址、金额（`amount` 为提交单位精确整数，`amount_base` 为库存单位）、状态、`request_id`、`created_at`；已分批时附 `batch_id`、`tx_hash`、`batch_status`（同批成员共享同一哈希）；终态拒绝为 `batch_status:"rejected"` + `rejection_reason` |
| `GET /api/claims/history` | 全局领取历史（`?limit=20&before=<id>&asset=ckb\|cwbtc`，默认 20 上限 50，按 `id` 倒序游标分页）；返回 `{items, next_before}`，不含 `source_ip`、`request_id` |
| `GET /api/config` | 返回 `mode`、`network`、`explorer`、`assets` |
| `GET /healthz` | 进程在线探针：固定 `200 {"status":"ok"}`，不访问数据库或节点 |

- **幂等与冲突**：`request_id` 全局唯一；相同 `request_id` + 相同规范化参数返回原记录（`deduped:true`，不重复占额度）；参数不同返回 `409 request_conflict`。收款身份为规范化 lock script（legacy 短地址与 CKB2021 全地址共享额度）。
- **错误码与公共响应**：`400 invalid_request`、`409 request_conflict`、`413`（body 超 16 KiB，Axum 默认拒绝）、`429 quota_exceeded`、`503 asset_unavailable`、`404 not_found`。公共响应不返回 `source_ip`。`500 internal_error` 的 `detail` 固定为 `"internal error"`（原始数据库错误只写服务端 `error!` 日志），其余 `detail` 截断到 256 字符并转义控制字符。`/api/*` 与 `/healthz` 响应统一带 `Cache-Control: no-store`；全部响应带 `X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: strict-origin-when-cross-origin`。返回 `429` 时页面错误提示下方会附带 GitHub Issue 链接，便于项目方联系维护团队申请更高测试额度。

**默认额度**（[架构 §3](../docs/architecture.md)，接单即占额度，幂等重试不重复占用；下表"IP"对 IPv6 指 `/64` 前缀）：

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
4. **RPC 超时与故障隔离**：节点与索引器复用带连接池的 HTTP client（TCP connect 超时 10s、单次常规 RPC 总超时 30s），杜绝半开连接无限挂起 worker；候选 cell `get_live_cell` 连续 3 次 RPC 传输故障即提前中止本轮扫描（`get_live_cell` 成功返回的 dead/不匹配 cell 会重置连续故障计数；若全部是正常 dead cell、0 RPC 错误，则返回 `Ok(None)` 走正常库存不足排队，不误报节点故障）；单资产组批报错只记录日志、不影响另一资产本轮组批。发送循环在单进程内**严格串行不重叠**（慢 tick 后错过周期用 `MissedTickBehavior::Skip` 顺延，不对 `tick()` 做 timeout 强杀取消——避免 `spawn_blocking` 里已发出的广播完成而 `send_attempts`/`last_send_at` 来不及落库的窗口）；每轮对账最多 5 路并发 `get_transaction` 查询、状态落库仍按 id 顺序串行执行；批次 `record_rejection` 仅在当前仍为 `batched/broadcast` 时转移（并发 tick 下旧的拒绝结果不会覆盖已 `confirmed` 批次，`note_outcome`/`note_send` 证据更新同样只作用于在途批次）。
5. **原生 CKB 与 cWBTC 热钱包严格隔离**：cWBTC 引擎只从专用 cWBTC 钱包的已确认、未占用、经 `get_live_cell` 复核的代币 cell 与普通 CKB cell 取输入。
