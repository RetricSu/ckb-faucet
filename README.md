# CKB Testnet Faucet

面向 `faucet.nervos.org` 的 CKB Pudge 测试网双资产水龙头：单个 Rust/Axum 服务提供同源领取页与申请 API，用 SQLite 短写事务做额度占用与队列，按资产组批后经官方 `ckb-sdk` 5.1.0 构造、签名、先持久化后广播真实 Pudge 交易（原生 CKB 与 cWBTC）。

**当前状态：部署准备（deployment preparation）。** 默认 release 构建与容器镜像只包含真实 Pudge 运行路径（双资产、仅 CKB、真实只接单/停发三种模式）；本仓库已完成真实试发与离线容器/浏览器回归，但尚未执行生产部署、推送、切流或操作线上热钱包。架构与切流方案见 [docs/architecture.md](docs/architecture.md)。

## 正式 Compose 快速启动（部署方入口）

前置条件：
- Docker Engine / Docker Desktop（含 BuildKit 与 Compose v2）；本地构建镜像需联网拉取 Rust/Debian 基础镜像与 crates 依赖。
- 两个**不同**的 Pudge 热钱包 0600 JSON 密钥文件（`{"private_key":"0x...","address":"ckt1..."}`，私钥绝不写入 `.env` 或镜像）；CKB 钱包备有原生 CKB，cWBTC 钱包备有 cWBTC 代币与 ≥200 CKB/笔的容量及手续费 CKB。
- 可用的 Pudge RPC 与索引器端点（默认公网 `https://testnet.ckb.dev` 与 `/indexer`）。
- 拉取 GHCR 正式镜像需该版本已发布（首发需先按 [docs/pudge-release-ghcr.md](docs/pudge-release-ghcr.md) 推送附注 tag `v0.1.0` 触发工作流，仅由 GitHub Actions 发布）；镜像尚未推送前请使用下方的源码构建方式启动。

```sh
cd faucet
cp .env.example .env
# 必须填写：.env 中的 FAUCET_CKB_SECRET_FILE 与 FAUCET_CWBTC_SECRET_FILE
# （默认 COMPOSE_FILE 加载 compose.yaml + compose.dual-asset.yaml 双资产；
#   原生 Linux 还需 chown 10001:10001 这两个 0600 文件；详见 faucet/README.md）
# 默认拉取 GHCR 正式镜像 ghcr.io/retricsu/ckb-faucet:v0.1.0（发布流程见 docs/pudge-release-ghcr.md）
docker compose pull
docker compose up -d --no-build            # 源码构建双资产：docker compose -f compose.yaml -f compose.build.yaml -f compose.dual-asset.yaml up --build -d
curl -fsS http://127.0.0.1:3000/healthz    # 进程 liveness -> {"status":"ok"}
curl -fsS http://127.0.0.1:3000/api/config # 模式、网络、可用资产与浏览器链接
```

仅需 CKB 单资产时，使用基础 `compose.yaml`（只需 `FAUCET_CKB_SECRET_FILE`，不依赖也不挂载 cWBTC 密钥）：

```sh
cd faucet
docker compose -f compose.yaml pull
docker compose -f compose.yaml up -d --no-build   # 可加 FAUCET_NO_SENDER=true 进入只接单/停发模式；源码构建叠加 -f compose.build.yaml --build
```

端口默认仅绑定 `127.0.0.1:3000`，对外域名、TLS 与访问控制由部署侧 ingress 终止。完整的启动/停发、受限密钥、持久卷、迁移先行与单发送器约束、全部配置项和已知边界见 **[faucet/README.md](faucet/README.md)**。

## 当前交付

- **正式双资产 Pudge 服务（`faucet/`）**：默认即真实发放，缺 `--db`/密钥、钱包同址、非 Pudge 链/创世哈希或旧 mock 库均拒绝启动；原生 CKB 与独立 cWBTC 热钱包隔离，支持真实只接单/停发（`FAUCET_NO_SENDER=true`）与同库只读库存盘点 CLI（`inventory_snapshot`）。真实试发证据：[CKB 批次](evidence/task-b3e1e94651-real-ckb-batch.json)、[cWBTC 批次](evidence/task-56da5fadf6-real-cwbtc-batch.json)（[验证报告](docs/verification-faucet-cwbtc.md)）。
- **容器与离线验收**：多阶段 `faucet/Dockerfile`（非 root `10001:10001`、持久 SQLite 卷、`/healthz` 健康检查、构建期校验无 mock 入口）、无密钥 `faucet/compose.yaml` + `faucet/.env.example`；合成密钥 + loopback stub 的容器验收脚本 `bash faucet/scripts/verify-container-dual-asset.sh`（[历史验证记录](docs/verification-container-dual-asset.md)）。
- **正式镜像与 GHCR 接入**：默认 `FAUCET_IMAGE=ghcr.io/retricsu/ckb-faucet:v0.1.0`；GitHub Actions 工作流 [.github/workflows/faucet-release.yml](.github/workflows/faucet-release.yml) 仅由推送附注 tag `v0.1.0` 触发（无手动触发、不更新 `latest`、拒绝覆盖同名版本），先按不可变 digest 暂存多架构制品并完成逐平台 manifest/config/layer digest 与运行时校验，再将同一 digest 提升为 `v0.1.0` 并绑定复核（`linux/amd64,linux/arm64`、provenance + SBOM、制品证据）；本地脚本 `bash faucet/scripts/publish-ghcr.sh --version v0.1.0` 仅构建并校验候选镜像（禁止本地推送），离线门禁自测见 `bash faucet/scripts/test-release-gate.sh`。发布、包可见性、部署拉取与回滚步骤见 **[GHCR 接入指南](docs/pudge-release-ghcr.md)**。
- **只读库存盘点与人工补仓运维**：值班速查与授权操作边界见 [双资产人工补仓值班 Runbook](docs/dual-asset-replenishment-runbook.md)；字段口径与选币公式见 [库存盘点与人工补仓操作稿](docs/inventory-and-manual-replenishment.md)。
- **链上验证工具（`verify/` 与根 crate）**：原生 CKB 两批互不重叠输入背靠背广播验证（[报告](docs/pudge-native-ckb-batch-verification.md)）；cWBTC 多收款转账验证（[报告](docs/verification-cwbtc.md)）。
- **高峰吞吐与并发边界实测**：同库多接单 + 单发送器基线、双发送器受控探索（保留单发送器约束）、空库迁移竞态与真实 Pudge 双资产确认延迟，见 [实测报告](docs/pudge-concurrency-throughput-benchmark.md)。

## 开发、模拟与测试入口（非正式运行）

本地模拟发送器、模拟库存、`pudge_stub` 和压测 harness 全部收敛在非默认 Cargo feature `local-mock` 或独立测试脚本中，**不进入普通/容器 release 构建**。离线 Rust 测试（默认与 `--features local-mock`）、无头浏览器回归（`npm run check:real` / `npm run check:mock`）、补仓演练和压测复跑命令统一见 **[docs/development-and-testing.md](docs/development-and-testing.md)**。
