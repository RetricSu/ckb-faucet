# CKB Testnet Faucet

CKB Pudge 测试网水龙头的重构项目。目标是在 `faucet.nervos.org` 提供 CKB 与 cWBTC 领取，由一个 Rust 服务处理额度、批量发币和交易恢复。

[完整重构方案与接手指南](docs/architecture.md)

当前主线已交付本地双资产模拟领取服务、真实 Pudge 原生 CKB 发放（已验收）及两项链上验证工具；真实 Pudge cWBTC 发放已在 `--real-ckb --real-cwbtc` 双资产实模式下完成真实试发（[验证报告](docs/verification-faucet-cwbtc.md)）。

- **本地模拟领取（`faucet/`）**：Rust/Axum + SQLite 队列，双资产申请 API、`request_id` 幂等、额度占用、模拟批量发送与重启恢复，并从 `/` 提供同源双资产领取页（静态 HTML/CSS/JS，无前端构建链），详见 [faucet/README.md](faucet/README.md)；一键无头浏览器回归见 [faucet/tests-browser/README.md](faucet/tests-browser/README.md)（`npm ci && npm run check:mock`）。
- **容器构建与双资产预发布样例（`faucet/`）**：多阶段 `faucet/Dockerfile`（`cargo build --release --locked`、非 root、持久 SQLite 卷、`/healthz` 健康检查）、无密钥 `faucet/compose.yaml` + `faucet/.env.example`（支持 `FAUCET_*` 环境变量，密钥由运行时挂载 0600 文件注入），离线容器验收脚本 `bash faucet/scripts/verify-container-dual-asset.sh`（loopback stub + 合成密钥 + 隔离卷），详见 [faucet/README.md](faucet/README.md) 与 [验证记录](docs/verification-container-dual-asset.md)。
- **真实 Pudge 原生 CKB（`--real-ckb`，已验收）**：显式 opt-in 的真实 CKB 组批、签名、先持久化后广播与恢复，已完成真实试发及页面「已上链」显示验证（[试发证据](evidence/task-b3e1e94651-real-ckb-batch.json)、[页面证据](evidence/task-b3e1e94651-page-display.md)）。
- **真实 Pudge cWBTC（`--real-ckb --real-cwbtc`）**：独立 0600 密钥文件 + 与 CKB 不同的专用 Pudge 热钱包，复用 ckb-sdk 5.1.0 `SudtTransactionBuilder` 与既有持久化/广播/对账状态机；已完成一笔双收款各 100 cWBTC 的真实链上发放与封闭库页面验证（[验证报告](docs/verification-faucet-cwbtc.md)、[试发证据](evidence/task-56da5fadf6-real-cwbtc-batch.json)）。
- **链上验证工具（`verify/` 与根 crate）**：原生 CKB 两批互不重叠输入背靠背广播并上链（[验证报告](docs/pudge-native-ckb-batch-verification.md)）；cWBTC 多收款转账验证（[验证报告](docs/verification-cwbtc.md)）。
- **高峰吞吐与多实例并发边界实测（`task_a45e186580`）**：同库多接单 + 单发送器基线、同库双发送器受控探索（保留单发送器约束）、空库迁移竞态与真实 Pudge 双资产小样本确认延迟，详见 [实测报告](docs/pudge-concurrency-throughput-benchmark.md)。
- **只读库存盘点与人工补仓运维**：值班人员直接执行入口见 [双资产人工补仓值班 Runbook](docs/dual-asset-replenishment-runbook.md)（三缺口区分、授权签名/广播、补后恢复与停手路径）；字段口径、选币公式与演练证据见 [库存盘点与人工补仓操作稿](docs/inventory-and-manual-replenishment.md)。
