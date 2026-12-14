# 开发、模拟与离线测试指南（非正式运行入口）

本文档收纳本地模拟发送器、模拟库存、loopback stub、浏览器回归、补仓演练与吞吐压测的复跑入口。本地页面预览见[原生启动说明](../README.md#2-本地开发原生启动)，部署见 [GHCR 运维手册](../faucet/README.md)。

## 1. 测试专用边界：`local-mock` feature

`faucet/Cargo.toml` 的默认 feature 为空：普通 `cargo build` / `cargo build --release` 与 `faucet/Dockerfile` 只编译真实 Pudge 路径（`PudgeRealEngine` + `PudgeNode`），不包含模拟引擎、`LocalNode`、`--mock-*` 参数或 `pudge_stub` 示例。

显式开启 `local-mock` 才会编入以下测试设施：

- `src/mock_engine.rs`：基于 `mock_inputs` 表与 `sha256(JSON)` 的确定性模拟交易引擎（CKB 每输入 500,000 CKB、cWBTC 每输入 1,000 cWBTC）。
- `sender::LocalNode`：内存确定性 mock RPC（接受后按 `--sender-confirm-ms` 确认）。
- CLI `--mock-seed` / `--mock-ckb-inputs` / `--mock-cwbtc-inputs` / `--sender-confirm-ms` 与对应 `FAUCET_MOCK_*` / `FAUCET_SENDER_CONFIRM_MS` 环境变量。
- `examples/pudge_stub.rs`：loopback JSON-RPC + 索引器 stub，以及 mock 专用集成测试 `tests/sender.rs` 与 `tests/concurrency.rs` 中的双发送器用例。

启用 `local-mock` 后，默认以模拟模式运行；`--real-ckb` 或 `FAUCET_REAL_CKB=true` 可在该构建中选用实模式。默认构建始终使用实模式，并拒绝模拟专用参数与环境变量。

## 2. 离线 Rust 测试

```sh
cd faucet
# 正式默认构建（real-only，共 60 项）：接单/额度/幂等、Pudge 门禁、CKB 与 cWBTC 构造签名、
# 重启重播、库存盘点、双接单并发，以及二进制级拒启与旧 mock 库拒绝（tests/startup.rs）
cargo test --offline --locked
# 完整测试（追加 mock 发送器 10 项恢复/竞态与双发送器 3 项边界，共 70 项）
cargo test --offline --locked --features local-mock
# 常用子集
cargo test --offline --locked --test pudge_cwbtc   # cWBTC 实模式 10 项（含 loopback stub 重启重播/索引滞后）
cargo test --offline --locked --test startup       # 正式二进制缺配置拒启、旧 mock 库拒绝、实模式只接单页面
```

根目录链上验证 crate：`cargo test --offline --locked`（在仓库根目录执行）。

## 3. 浏览器回归（无头 Chromium）

前置：从仓库根目录执行 `cd faucet/tests-browser && npm ci`（需要本机已有 Chromium/Chrome，自动探测 `~/Library/Caches/ms-playwright` 或系统 Chrome；详见 [faucet/tests-browser/README.md](../faucet/tests-browser/README.md)）。

```sh
# 正式实模式浏览器回归（推荐）：默认 real-only faucet + loopback pudge_stub + 合成 0600 密钥
npm run check:real
# 旧 mock 页面回归（page-check.js + async-check.js）：显式 --features local-mock
npm run check:mock
```

`check:real` 覆盖正式页面 Pudge 标识、无「本地模拟」文案、CKB 与 cWBTC 提交到 `confirmed`（「已上链」+ `testnet.explorer.nervos.org` 链接），以及 `/api/config` 读取失败时禁用提交且不回退 mock 文案。`check-mock.js` 会为 `page-check.js`（桌面双栏、768px 单列、Tab 键盘回路、320px/414px 窄屏长地址/哈希、仅 CKB 禁用态、迟到配置重渲染等）与 `async-check.js`（提交快照、in-flight 防重入、迟到响应失效、存储退化、恢复优先级）各建独立临时 SQLite 与动态端口。

也可对真实试发库的临时只读副本用 `--no-sender` 复跑 [faucet/tests-browser/real-page-check.js](../faucet/tests-browser/real-page-check.js)（用法见 tests-browser README）。

## 4. 容器离线验收（合成数据 + loopback stub）与正式镜像构建

```sh
bash faucet/scripts/verify-container-dual-asset.sh
```

脚本执行：默认与 `local-mock` 两套离线锁定测试 → `docker build`（构建期断言 `--help` 无 mock、裸启动缺配置退出码非 0）→ 临时目录生成 0600 合成密钥 → 启动 loopback `pudge_stub` → 独立 Compose 项目 + 隔离命名卷启动双资产实模式容器（`compose.yaml` + `compose.dual-asset.yaml`）→ 校验 `/healthz`、`/api/config`、CKB + cWBTC 领取至 `confirmed`、幂等与 409、重启不重发 → 仅 CKB + 停发模式（仅 `-f compose.yaml` 与单把 CKB 密钥，不挂载 cWBTC 密钥，双资产缺 cWBTC 密钥在 Compose 插值阶段拒绝）→ 两钱包同址拒绝启动、镜像无凭据/DB/stub 扫描 → 自动清理容器、卷、镜像与临时目录（curl 均带 `--max-time 10`）。历史验收记录见 [verification-container-dual-asset.md](verification-container-dual-asset.md)。

构建并校验正式 GHCR 标签的本地镜像（不推送远程）：

```sh
bash faucet/scripts/publish-ghcr.sh --version v0.1.1
```

推送多架构镜像到 GitHub Container Registry 只能使用推送附注 tag `v0.1.1` 触发的 `.github/workflows/faucet-release.yml`（不更新 `latest`，拒绝覆盖同名标签）；本地脚本禁止 `--push`。首发门禁离线自测运行 `bash faucet/scripts/test-release-gate.sh`，详见 [Pudge 正式镜像发布与 GHCR 接入指南](pudge-release-ghcr.md)。

## 5. 库存盘点与同钱包人工补仓演练

```sh
bash faucet/scripts/verify-inventory-replenishment.sh [--evidence-out PATH]
```

使用默认 real-only `faucet` 二进制 + `pudge_stub`（`--no-auto-confirm` / `indexer_lag`）+ 只读 `inventory_snapshot` CLI，在临时 SQLite 上复跑：首批耗尽在途 → 第二波排队与索引滞后不复用输入 → 同热钱包补仓 → 恢复发放 → 重启零重复广播。字段与值班步骤见 [inventory-and-manual-replenishment.md](inventory-and-manual-replenishment.md) 与 [dual-asset-replenishment-runbook.md](dual-asset-replenishment-runbook.md)。

## 6. 模拟启动与吞吐压测

真实 Pudge 联调见根目录 README 的[原生启动说明](../README.md#2-本地开发原生启动)。需要离线开发时，使用独立的模拟数据库和另一个端口。请在未加载部署环境变量的终端从仓库根目录运行：

```sh
faucet_mock_dir="$(mktemp -d)"
cargo run --locked --manifest-path faucet/Cargo.toml --features local-mock --bin faucet -- \
  --db "$faucet_mock_dir/faucet.db" --addr 127.0.0.1:3001
```

打开 `http://127.0.0.1:3001/` 查看模拟页面，右上角显示「本地模拟」，`/api/config` 返回 `mode=mock`。若端口已占用，请换一个空闲端口。上面的 `npm run check:real` 使用正式构建、合成密钥与本机 stub。这个回归的页面也显示「Pudge 实模式」，交易确认由 stub 返回。核对实际链上连接时，检查服务的 RPC / 索引器配置并使用[原生实模式启动步骤](../README.md#2-本地开发原生启动)。

从仓库根目录运行吞吐与多实例并发基准：

```sh
bash faucet/scripts/bench-throughput.sh --evidence-out evidence/rerun-local.json
```

压测覆盖回环 HTTP 25/100/200 并发（mock 单实例与双接单）、loopback stub 下的实模式组批广播、双接单+单发送器与双发送器争用边界，详见 [pudge-concurrency-throughput-benchmark.md](pudge-concurrency-throughput-benchmark.md)。

## 7. 根 crate / `verify/` 链上验证 harness

- 根 crate（`cwbtc-verify`）：`cargo run -- keygen|info|balance|send|inspect`，用于 Pudge cWBTC 多收款真实试发与守恒核对，见 [verification-cwbtc.md](verification-cwbtc.md)。
- `verify/`（独立 crate）：原生 CKB 两批互不重叠输入背靠背验证（`bash verify/mock_demo.sh` 可用其自带 `verify/mock_rpc.py` 离线演示恢复语义），见 [pudge-native-ckb-batch-verification.md](pudge-native-ckb-batch-verification.md)。

## 8. 历史验证文档说明

`docs/verification-*.md` 与 `docs/pudge-concurrency-throughput-benchmark.md` 记录了各任务当时的测试计数与运行结果（当时默认启动为本地 mock）；当前默认 release 已切换为仅真实 Pudge 模式，复跑请以本文档与 [faucet/README.md](../faucet/README.md) 的命令为准。本轮正式入口收口的复跑摘要见 [../evidence/task-5daba06d91-prod-entry-verification.json](../evidence/task-5daba06d91-prod-entry-verification.json)。
