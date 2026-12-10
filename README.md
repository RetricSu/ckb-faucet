# CKB Testnet Faucet

CKB Pudge 测试网水龙头的重构项目。目标是在 `faucet.nervos.org` 提供 CKB 与 cWBTC 领取，由一个 Rust 服务处理额度、批量发币和交易恢复。

[完整重构方案与接手指南](docs/architecture.md)

当前交付为方案文档与两项链上验证工具。实现从 Pudge 上的原生 CKB 批量转账与现有 cWBTC 多收款转账验证开始。

- 原生 CKB 批量发放 Pudge 链上验证已完成（两批互不重叠输入背靠背广播并上链）：[验证报告](docs/pudge-native-ckb-batch-verification.md)，工具在 `verify/`，逐笔证据在 `verify/evidence/`。
- `faucet/` — 本地可运行的最小接单服务（Rust/Axum + SQLite 队列）：双资产申请 API、`request_id` 幂等、额度占用与状态查询，并由同一服务从 `/` 提供同源双资产领取页（静态 HTML/CSS/JS，无前端构建链），详见 [faucet/README.md](faucet/README.md)。
