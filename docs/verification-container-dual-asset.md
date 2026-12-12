# Pudge 双资产容器预发布准备与离线验收记录

任务：`task_a30033cf2a`（Pudge 预发布准备：容器构建、双资产配置样例与隔离启动验证）。
脱敏证据摘要见 [`../evidence/task-a30033cf2a-container-dual-asset.json`](../evidence/task-a30033cf2a-container-dual-asset.json)。
本单只交付可复现容器构建入口、无密钥双资产启动样例与本地隔离验收；不部署、不切流、不推远程、不接真实链、不改生产钱包或权限。库存与人工补仓、UI、备份恢复、故障处置均不在本单范围。

## 1. 交付物与入口

| 路径 | 作用 |
| --- | --- |
| `faucet/Dockerfile` | 多阶段构建：`rust:1-slim-bookworm` 执行 `cargo build --release --locked --bin faucet`（BuildKit cache mount 缓存 cargo/target），运行层 `debian:bookworm-slim` 仅装 `ca-certificates`、`curl`、`libssl3`；非 root `10001:10001`；`VOLUME /var/lib/faucet`；内置 `/healthz` `HEALTHCHECK` |
| `faucet/.dockerignore` | 构建上下文排除 `target/`、`*.db*`、`.secrets/`、`.env*`、`tests-browser/node_modules/` |
| `faucet/compose.yaml` | 双资产实模式启动样例：`FAUCET_REAL_CKB=true`、`FAUCET_REAL_CWBTC=true`；命名卷持久 SQLite `/var/lib/faucet/pudge-dual.db`；loopback 端口绑定 `127.0.0.1:${FAUCET_PORT:-3000}:3000`；Compose `secrets` 运行时注入两个 0600 密钥文件；`/healthz` 健康检查；`no-new-privileges:true` + `cap_drop: [ALL]` |
| `faucet/.env.example` | 无密钥环境变量样例（只含运行时密钥文件路径与 RPC/手续费/确认数配置） |
| `faucet/src/config.rs` + `faucet/src/main.rs` | 新增 `FAUCET_*` 环境变量解析，优先级 **CLI 参数 > 环境变量 > 默认值**；密钥只接受挂载文件路径，拒绝从环境变量读取私钥明文；附 5 项单元测试 |
| `faucet/examples/pudge_stub.rs` | 本地 loopback stub Pudge 节点 + 索引器：钉死 Pudge chain 与创世哈希，提供合成 CKB/cWBTC 热钱包 live cells、`estimate_cycles`、`send_transaction`、`get_transaction`（committed）及 `GET /__stats` 观测口 |
| `faucet/scripts/verify-container-dual-asset.sh` | 一键可复跑离线容器验收：离线锁定测试 → 构建镜像 → 临时目录生成 0600 合成密钥 → loopback stub → 独立 Compose 项目/命名卷启动 → 健康检查/配置/双资产领取/幂等/409/重启持久化/钱包隔离拒绝/镜像无凭据扫描 → 自动清理 |

## 2. 配置样例（无密钥）

```sh
cd faucet
docker build -t pudge-faucet:pre .
cp .env.example .env   # 填入运行时 0600 JSON 密钥文件路径；Linux 下 chown 10001:10001
docker compose up -d --no-build
curl -fsS http://127.0.0.1:3000/healthz
curl -fsS http://127.0.0.1:3000/api/config
```

- 镜像默认 `FAUCET_ADDR=0.0.0.0:3000`、`FAUCET_DB=/var/lib/faucet/pudge-dual.db`。
- 密钥文件格式沿用既有 `load_secrets`：`{"private_key":"0x...","address":"ckt1..."}`，权限必须为 `0600`（组/其他位为 0），且 CKB 与 cWBTC 热钱包推导出的 lock 必须不同，否则启动即拒绝。
- 健康检查 `/healthz` 仅为 liveness（进程在线），不查 SQLite/钱包/节点，不代表可发币（readiness 未实现）。

## 3. 离线验收复跑命令

```sh
bash faucet/scripts/verify-container-dual-asset.sh
```

### 实测结果

全部命令在任务工作树（macOS arm64 / Docker Desktop 29.2.0 / rustc 1.99.1）实测通过：

1. **Cargo 离线锁定测试**
   ```sh
   cargo test --offline --locked --manifest-path faucet/Cargo.toml
   ```
   结果：**64 passed / 0 failed**（lib 16、bin 0、intake 10、pudge 18、pudge_cwbtc 10、sender 10），含新增 `config::tests` 5 项。根 crate `cargo test --offline --locked` 亦通过。

2. **配置样例静态校验**
   ```sh
   FAUCET_CKB_SECRET_FILE=/tmp/.../ckb-hot.json FAUCET_CWBTC_SECRET_FILE=/tmp/.../cwbtc-hot.json \
     docker compose -f faucet/compose.yaml config --quiet
   ```
   结果：通过；未提供密钥文件路径变量时按 `:?` 立即报错退出。

3. **容器构建与 mock `/healthz` 最小冒烟**
   ```sh
   docker build -t pudge-faucet:pre faucet
   ```
   - 镜像 ID：`sha256:59497109a7c6555a28fba4e9c474b0c3e39ece1713cf8a94dd1a99e714df5d30`，大小 `123MB`（`linux/arm64`），容器内 `cargo build --release --locked` 完成（rustc 1.100.1）。
   - 以默认 mock 模式启动容器：健康检查转为 `healthy`，`GET /healthz` → `{"status":"ok"}`，`GET /api/config` → `{"mode":"mock","network":"local-mock",...}`，容器已清理。

4. **双资产实模式隔离验收（`bash faucet/scripts/verify-container-dual-asset.sh`）**
   - **启动与配置**：非 root `uid=10001(faucet)` 直接读取宿主挂载的 `0600` 合成密钥（未放宽权限、未切 root），容器转为 `healthy`。
     - `GET /healthz` → `{"status":"ok"}`
     - `GET /api/config` → `{"assets":["ckb","cwbtc"],"explorer":"https://testnet.explorer.nervos.org","mode":"pudge-real","network":"ckb_testnet"}`
   - **领取 → 组批 → 签名 → 广播 → 确认**（经 `host.docker.internal` 访问宿主 loopback stub）：
     - CKB：`POST /api/claims`（10,000 CKB）→ `{"id":1,"status":"queued","deduped":false}` → `GET /api/claims/1` 到达 `confirmed`，`batch_id=1`，`tx_hash=0x71d6e88a158e07bac485e5c2836cd75466481e86b1209b769c8d1ebdfa6655a2`（stub 观测 460B、1 输入、2 输出）。
     - cWBTC：`POST /api/claims`（100 cWBTC）→ `{"id":2,"status":"queued","deduped":false}` → `GET /api/claims/2` 到达 `confirmed`，`batch_id=2`，`tx_hash=0x8ede62a00c76b4f73d9cd21c75dccba3859d31a83df8ec0246d66b1f84d12a94`（stub 观测 868B、2 输入＝代币 cell + 普通 CKB cell、3 输出＝收款 + 代币找零 + CKB 找零）。
     - stub `/__stats`：`send_calls=2`、`spent_outpoints=3`，`get_cells=2`、`get_indexer_tip=2`、`get_live_cell=24`、`estimate_cycles=3`、`get_transaction=2`。
   - **幂等与冲突**：同 `request_id` 重试返回 `{"deduped":true,"id":1,"status":"confirmed"}`；同 `request_id` 改金额返回 HTTP `409 request_conflict`。
   - **重启持久化**：`docker compose restart faucet` 后重新转为 `healthy`，claim 1 查询结果逐字段不变，命名卷内保留 `pudge-dual.db` / `-wal` / `-shm`，stub `send_calls` 仍为 `2`（仅重跑只读 chain/genesis 门禁，无重复广播）。
   - **钱包隔离拒绝**：同一密钥文件同时作为 CKB 与 cWBTC 密钥启动时退出码 `1`，报 `cWBTC hot wallet must be a dedicated Pudge wallet different from the native CKB hot wallet`，日志不含私钥。
   - **无凭据检查**：镜像文件系统无 `.db`、`.secrets`、`private_key` 或 stub 文件；镜像 history 不含合成私钥；`compose.yaml` / `.env.example` / `Dockerfile` 无硬编码密钥。脚本退出后无残留容器、命名卷或临时目录。

5. **验证过程中复现并最小修复的问题**
   - 原 `main.rs` 仅支持 CLI 参数：抽出 `src/config.rs` 支持 `FAUCET_*` 环境变量（CLI 优先），并补 5 项单元测试。
   - 验收脚本在 macOS Bash 3.2 `set -u` 下展开空数组报错（`STUB_ARGS[@]: unbound variable`）：改为按平台显式分支启动 stub。
   - 重启断言原先比较整个 stub 计数（包含重启时合法重跑的只读 chain/genesis 门禁调用）：收窄为断言 `send_calls`、`transactions`、`spent_outpoints` 不变。
   - `docker compose down -v` 不删除自定义名称的卷：脚本清理阶段补 `docker volume rm "$VOLUME"`。
   - 独立只读评审（Sentinel，Pi / kimi-coding / kimi-for-coding）：结论 **Pass（无阻断项）**；已采纳其 4 项收尾建议——`.dockerignore` 补齐 `.env.*` + `!.env.example`、Linux 下 stub 优先绑定 docker bridge 网关 IP 并注明 0600 密钥属主前置条件、`--help` 在实模式校验前短路返回、mock 输入数量 env 改用 `u32::try_from` 拒绝溢出。

6. **环境限制与处理记录**
   - Docker Desktop 初始未运行（已启动用于本地隔离验收）。
   - 宿主代理单连接约 55–65 KB/s，且大文件连接数分钟即被重置：`docker pull debian:bookworm-slim`（28MB 基础层）正常完成，但 `docker pull rust:1-slim-bookworm` 在 255MB 层 `sha256:3ba363d51cb1…` 上反复超时重试（`Retrying in 5 seconds`）。
   - 为不修改全局 Docker 配置、不导入未验证镜像层，改用同一官方仓库 `registry-1.docker.io` 的 `rust:1-slim-bookworm` arm64 manifest（`sha256:84f97561042dd55e7468b69947699e96dd6bbc2471f7b7912f0623a3a7baf5b8`），以可续传 Range 请求拉取两个层，并逐层核对 SHA-256 与官方 OCI manifest 完全一致后才 `docker load`（`rustc --version` = 1.100.1）。Dockerfile 本身未做任何环境特化改动。

## 4. 覆盖边界

- **Cargo 单元/集成测试（`cargo test --offline --locked --manifest-path faucet/Cargo.toml`）**：覆盖接单、额度、幂等、SQLite WAL/短写事务、发送器恢复、原生 CKB 与 cWBTC 真实交易构造/签名（离线内存/loopback stub）及新增 `FAUCET_*` 配置解析（CLI 覆盖 env、布尔解析、实模式校验、CKB 金额解析）。
- **容器离线验收（`verify-container-dual-asset.sh`）**：覆盖 Linux 容器内真实 release 二进制的启动、健康检查、双资产 `/api/config`、从 HTTP `POST /api/claims` 入队到真实 ckb-sdk 5.1.0 构造/签名、SQLite 输入占用、loopback JSON-RPC 广播与确认、重启持久化与拒绝重复广播，以及镜像/样例无凭据。
- **未覆盖层**：未连接真实 Pudge 节点或公网索引器、未使用真实测试网资金/热钱包、未验证公网延迟下的链上确认、未做多副本高可用、备份恢复、库存补仓、监控告警、TLS/入口鉴权或切流回滚。
