# CKB Testnet Faucet

CKB Pudge 测试网水龙头的重构项目。目标是在 `faucet.nervos.org` 提供 CKB 与 cWBTC 领取，由一个 Rust 服务处理额度、批量发币和交易恢复。

[完整重构方案与接手指南](docs/architecture.md)

当前主线已交付本地双资产模拟领取服务、真实 Pudge 原生 CKB 发放（已验收）及两项链上验证工具；真实 cWBTC 发放尚未验收（`--real-ckb` 仅支持 CKB，cWBTC 申请在该模式直接拒绝）。

- **本地模拟领取（`faucet/`）**：Rust/Axum + SQLite 队列，双资产申请 API、`request_id` 幂等、额度占用、模拟批量发送与重启恢复，并从 `/` 提供同源双资产领取页（静态 HTML/CSS/JS，无前端构建链），详见 [faucet/README.md](faucet/README.md)；一键无头浏览器回归见 [faucet/tests-browser/README.md](faucet/tests-browser/README.md)（`npm ci && npm run check:mock`）。
- **真实 Pudge 原生 CKB（`--real-ckb`，已验收）**：显式 opt-in 的真实 CKB 组批、签名、先持久化后广播与恢复，已完成真实试发及页面「已上链」显示验证（[试发证据](evidence/task-b3e1e94651-real-ckb-batch.json)、[页面证据](evidence/task-b3e1e94651-page-display.md)）。
- **链上验证工具（`verify/`）**：原生 CKB 两批互不重叠输入背靠背广播并上链（[验证报告](docs/pudge-native-ckb-batch-verification.md)）；cWBTC 多收款转账验证（[验证报告](docs/verification-cwbtc.md)，逐笔证据在 `verify/evidence/` 与 `evidence/`）。后者为独立工具验证，不代表水龙头已支持真实 cWBTC 发放。
