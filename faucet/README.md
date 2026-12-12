# faucet — 本地接单服务 + 模拟批量发送器（双资产申请 API + SQLite 队列 + 同源领取页）

对应 `docs/architecture.md` 第 3–7 节的本地演示实现：接单、查询、状态、额度占用，
加上**确定性的模拟批量发送器**（SQLite + 本地 mock RPC；不接真实节点、钱包、资金、部署、签名）。
另有**显式 opt-in 的真实 Pudge CKB 模式**（`--real-ckb`，仅 CKB）：用 ckb-sdk 构造并
签名真实原生 CKB 交易，先持久化签名交易/哈希/成员/输入占用再广播，恢复沿用原字节
原哈希重播；cWBTC 申请在该模式直接被拒，绝不标为链上发放。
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

**真实 Pudge CKB 模式**（显式 opt-in，仅 CKB；默认仍为本地 mock）：

```sh
cargo run -- --real-ckb --db pudge-real.db --addr 127.0.0.1:3000 \
  --pudge-secrets ../.secrets/faucet-pudge.json
```

| 实模式要求 | 说明 |
| --- | --- |
| 专用 SQLite 库 | 必须显式 `--db`；`meta.sender_mode` 标记(mock↔实模式互斥)，含 mock 输入库存的库拒绝启动实模式 |
| 密钥文件 | `--pudge-secrets` JSON（`{"private_key","address"}`），权限 0600 且不可被组/其他读取，gitignored；私钥不进日志/错误/证据 |
| Pudge 门禁 | 启动与每次广播前校验 `chain=ckb_testnet` 与创世哈希（钉死 0x10639e08…3f9606）；不匹配拒绝广播 |
| 输入选择 | 仅本热钱包的已确认（默认 ≥4 确认）、无 type、空 data 的 live cell，经索引器+节点 `get_live_cell` 双重复核，且不在 `input_occupancies` 中 |
| 手续费 | 节点重量公式 max(体积, cycles×0.0001705714)×1000 shannons/KW + 1000 shannons 余量，硬上限 `--pudge-max-fee-ckb`（默认 0.01）；恒有 输入−输出−找零 == 手续费 |
| cWBTC | 仅传 `--real-ckb`（未加 `--real-cwbtc`）时 intake 直接拒绝（503 asset_unavailable）；发送器引擎只支持 CKB |

发送安全语义与 mock 完全一致（先持久化后广播、超时保持状态、节点明确查无才按退避
重播原字节、明确拒绝/输入冲突停在可查状态）；节点 RPC 全部在 SQLite 写事务之外、
阻塞线程上执行。页面经 `GET /api/config` 感知模式：mock 保留「本地模拟」原文案，
实模式把节点实际确认显示为「已上链」并附区块浏览器链接。2026-12-10 真实试发证据：
`../evidence/task-b3e1e94651-real-ckb-batch.json`（脱敏：哈希、输入输出金额、费用、
找零、确认状态与复跑命令）。

**真实 Pudge CKB + cWBTC 双资产模式**（再加显式 `--real-cwbtc` 与独立 cWBTC 热钱包）：

```sh
cargo run -- --real-ckb --real-cwbtc --db pudge-dual.db --addr 127.0.0.1:3000 \
  --pudge-secrets ../.secrets/ckb-hot.json \
  --pudge-cwbtc-secrets ../.secrets/cwbtc-hot.json \
  [--pudge-cwbtc-max-fee-ckb 0.01]
```

| 双资产要求 | 说明 |
| --- | --- |
| 钱包隔离 | `--pudge-cwbtc-secrets` 推导出的 lock 必须与 `--pudge-secrets` 不同，相同则拒绝启动；两文件均须 0600 且 gitignored，私钥不进日志/证据 |
| cWBTC 构造 | 独立模块 `src/pudge_cwbtc.rs`，使用 ckb-sdk 5.1.0 高层 `SudtTransactionBuilder` + 固定 Pudge cWBTC type script / code cell dep；每收款输出固定 100 cWBTC（16 字节小端）+ 200 CKB；库存不足整批时按可负担前缀组批 |
| 输入与找零 | 代币输入与补容量/付费的普通 CKB 输入仅取专用 cWBTC 钱包已确认（默认 ≥4 确认）、未占用且经节点 `get_live_cell` 复核的 live cell；签后逐项复核收款 lock/type/容量、代币守恒、代币找零、容量找零与手续费上限，最终实际输入与 `input_occupancies` 完全一致 |
| 页面与配置 | `/api/config` 返回 `assets`（双资产实模式 `["ckb","cwbtc"]`，仅 CKB 实模式 `["ckb"]`）；仅 CKB 实模式页面将 cWBTC Tab 标为未开放并禁用提交 |
| 只接单→发送器 | 实模式启动（含 `--no-sender`）即写入 `meta.sender_mode=pudge-ckb-real`，先只接单再对同一专用库开启发送器可直接识别，不会误判为外部库 |

2026-12-12 双资产真实试发证据：[`../evidence/task-56da5fadf6-real-cwbtc-batch.json`](../evidence/task-56da5fadf6-real-cwbtc-batch.json)，
验证报告见 [`../docs/verification-faucet-cwbtc.md`](../docs/verification-faucet-cwbtc.md)。

### 环境变量与容器预发布启动（无密钥样例）

`faucet` 的全部启动参数都支持 `FAUCET_*` 环境变量，优先级为 **CLI 参数 > 环境变量 > 默认值**
（`src/config.rs`）。密钥只通过环境变量传入挂载的 0600 JSON 密钥文件路径
（`FAUCET_PUDGE_SECRETS` / `FAUCET_PUDGE_CWBTC_SECRETS`），绝不从环境变量读取私钥明文。

| 环境变量 | 对应 CLI 参数 | 默认 / 说明 |
| --- | --- | --- |
| `FAUCET_DB` | `--db` | `faucet.db`；实模式必须显式指定专用库（如 `/var/lib/faucet/pudge-dual.db`） |
| `FAUCET_ADDR` | `--addr` | `127.0.0.1:3000`；容器内设为 `0.0.0.0:3000` |
| `FAUCET_NO_SENDER` | `--no-sender` | `false`；`true`/`1` 时只接单 |
| `FAUCET_REAL_CKB` / `FAUCET_REAL_CWBTC` | `--real-ckb` / `--real-cwbtc` | `false`；双资产实模式两者均须为 `true` |
| `FAUCET_PUDGE_SECRETS` / `FAUCET_PUDGE_CWBTC_SECRETS` | `--pudge-secrets` / `--pudge-cwbtc-secrets` | 运行时挂载的 0600 JSON 密钥文件路径；两钱包 lock 必须不同 |
| `FAUCET_PUDGE_RPC` / `FAUCET_PUDGE_INDEXER` | `--pudge-rpc` / `--pudge-indexer` | `https://testnet.ckb.dev`（`/indexer`）；启动与每次广播前校验 chain + 创世哈希 |
| `FAUCET_PUDGE_MAX_FEE_CKB` / `FAUCET_PUDGE_CWBTC_MAX_FEE_CKB` | `--pudge-max-fee-ckb` / `--pudge-cwbtc-max-fee-ckb` | `0.01`；每批手续费硬上限（CKB） |
| `FAUCET_PUDGE_CONFIRMATIONS` | `--pudge-confirmations` | `4`（最小钳制为 1） |
| `FAUCET_SENDER_MAX_RECIPIENTS` / `FAUCET_SENDER_POLL_MS` / `FAUCET_SENDER_CONFIRM_MS` | `--sender-max-recipients` / `--sender-poll-ms` / `--sender-confirm-ms` | `100` / `500`（实模式默认 10000）/ `500` |
| `FAUCET_MOCK_SEED` / `FAUCET_MOCK_CKB_INPUTS` / `FAUCET_MOCK_CWBTC_INPUTS` | `--mock-seed` / `--mock-ckb-inputs` / `--mock-cwbtc-inputs` | 仅本地 mock 模式生效 |

仓库提供可复现的多阶段构建入口与无密钥双资产启动样例：

- `Dockerfile` + `.dockerignore`：以 `rust:1-slim-bookworm` 执行 `cargo build --release --locked`，
  运行层为 `debian:bookworm-slim`（仅 `ca-certificates`/`curl`/`libssl3`，非 root `10001:10001`，
  持久卷 `/var/lib/faucet`，内置 `/healthz` 健康检查）；构建上下文排除 `target/`、`*.db`、`.secrets/`。
- `compose.yaml` + `.env.example`：双资产实模式（`FAUCET_REAL_CKB=true`、`FAUCET_REAL_CWBTC=true`）、
  命名卷持久 SQLite、loopback 端口绑定（默认 `127.0.0.1:3000`）、`/healthz` 健康检查，
  密钥通过 Compose `secrets` 在运行时注入，仓库与镜像均不含凭据。

```sh
cd faucet
docker build -t pudge-faucet:pre .
cp .env.example .env   # 填入运行时 0600 密钥文件路径（Linux 下 chown 10001:10001）
docker compose up -d --no-build
curl -fsS http://127.0.0.1:3000/healthz
curl -fsS http://127.0.0.1:3000/api/config
```

**离线容器验收（loopback stub + 合成密钥 + 隔离 SQLite）**：
`bash faucet/scripts/verify-container-dual-asset.sh` 一键构建镜像、生成临时 0600 合成密钥、
启动本地 stub Pudge 节点/索引器（`examples/pudge_stub.rs`），在独立 Compose 项目与命名卷中
实测 `/healthz`、`/api/config`、CKB 与 cWBTC 领取到 `confirmed`、幂等/409、容器重启不重发、
钱包隔离拒绝及镜像无凭据扫描；退出时自动清理容器、卷与临时目录。
实测记录与覆盖边界见 [`../docs/verification-container-dual-asset.md`](../docs/verification-container-dual-asset.md)。

### 实模式运维：只读库存盘点与人工补仓

值班人员直接执行的双资产人工补仓步骤（速查清单、三缺口区分、Compose 静态盘点、授权签名/广播、补后恢复与停手路径）见
[`../docs/dual-asset-replenishment-runbook.md`](../docs/dual-asset-replenishment-runbook.md)；
选币口径、字段定义与演练证据见
[`../docs/inventory-and-manual-replenishment.md`](../docs/inventory-and-manual-replenishment.md)。
只读盘点 CLI（不建库、不迁移、不写库，默认仅允许 loopback RPC）：

```sh
cargo run --offline --locked --example inventory_snapshot -- \
  --db /path/to/pudge-dual.db --asset all \
  --secrets /path/to/ckb-hot.json --cwbtc-secrets /path/to/cwbtc-hot.json \
  --rpc http://127.0.0.1:18114 --indexer http://127.0.0.1:18114
```

可复跑本地隔离补仓演练：`bash scripts/verify-inventory-replenishment.sh`（仅 loopback stub + 合成 0600 密钥 + 隔离 SQLite，不触真实链或真实广播）。

### 实模式运维：终止批次的输入占用

按架构 §6，被明确拒绝/输入冲突的批次保持终止状态，其输入占用**默认且持续保持**，
原哈希、原字节、拒绝原因与占用记录全部留作人工核对证据。

注意：**不能**以「某一节点查无该交易」作为「绝不可能上链」的充分条件——已提交交易可能因
节点裁剪、索引延迟或重组暂时查无（发送器也只把「明确拒绝」作终止，把「查无」用于按退避
重播原字节）。因此本仓库不提供按此假设删除占用的可执行 SQL。

只有在人工完成以下核查、并确认交易绝未上链之后，才可个案释放占用（由运维在受控会话中
自行执行 DELETE，并先把证据写入批次 `last_rpc_outcome`）：

1. 不止一个独立节点/浏览器按哈希查无，且交易已过合理的重组窗口；
2. 该批每个输入 `get_live_cell` 仍返回 `live` 且仍属本热钱包（未被任何交易花掉）；
3. 钱包流水核对无对应付款记录。

设计立场（F-B 裁决）：运行期恢复语义以**所配置的、已通过 chain+创世哈希门禁的节点**为
权威来源——「明确查无」驱动受控重播、双重复核后的「明确拒绝」进入终止（架构 §6 的既定
语义）。这不要求单个后端的全局正确性：占用持续保持，任何误判只影响展示状态，不影响
资金安全；需要更高保证的运营方按上述人工核查路径处理。

任何一条不满足（交易已上链、或输入已被花掉）都禁止释放：输入已被花掉说明链上有以本
钱包为付款方的交易，必须先人工核对钱包流水。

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

## 领取页面（同源静态资源）

同一个 Axum 服务从 `/` 提供双资产领取页：独立静态文件 `static/index.html`、
`static/app.css`、`static/app.js`（无前端构建链），由 `src/static_files.rs`
在编译期 `include_str!` 嵌入并提供 `/`、`/app.css`、`/app.js`（`src/routes.rs`
只做合并，API 与发送器边界不变）。

- 桌面为「左侧领取表单 + 右侧申请状态轨」双栏工作台，窄屏（<1024px）按
  领取 → 结果纵向单列排列；状态区展示受理 → 组批 → 广播 → 确认四段紧凑进度
  与空闲引导，不展示公共接口未提供的实时余额或剩余额度。
- 两个可键盘操作的资产 Tab（方向键/Home/End 切换），默认 CKB，`/?asset=cwbtc`
  直达 cWBTC（旧入口/Fiber 文档深链）；切换保留地址输入（architecture §3）。
- CKB 金额 10,000 / 100,000 / 300,000 单选，cWBTC 固定 100。
- 复用 `POST /api/claims` 与 `GET /api/claims/{id}`：相同资产+地址+金额的重试
  （连续点击、网络未知）复用同一 request_id（本机按参数记录，互不覆盖；
  页面存储不可用时退化为本次页面生命周期内的内存记录），修改参数才生成
  新 request_id；提交时捕获参数快照，等待响应期间切 Tab/改地址不影响受理
  结果的归属；提交有 in-flight 防重入。
- 受理后展示申请 ID 并轮询 queued → batched → broadcast → confirmed /
  failed（batch_status rejected 附原因），终态停止，网络失败自动恢复查询；
  只有当前跟踪的申请可更新 UI 并安排下一轮（代际守卫，迟到响应失效）。
- 刷新后经 URL hash（`#claim=<id>`）或本机存储恢复，恢复对象以最近实际
  受理的 ID 为准，表单以服务端记录回填；Tab 切换更新 `?asset=` 时保留
  `#claim=`，显式深链不被恢复逻辑覆盖。
- 页面显著标注本地模拟：mock 哈希可复制核对，不生成链上链接；不回显申请人 IP。
- 浏览器仅做基本输入检查（ckt1 前缀/字符集/长度），400/409/429 与网络错误的
  提示文案区分展示，服务端校验为准。

浏览器自动化验证（无头 Chromium，playwright-core）见
[`tests-browser/README.md`](tests-browser/README.md)：`page-check.js` 覆盖
基础行为、桌面双栏工作台与 768px 单列堆叠、Tab Home/End 键盘焦点、
320px/414px 长地址与完整哈希窄屏回归、仅 CKB 实模式 cWBTC 禁用与键盘回路；
`async-check.js` 覆盖提交快照归属、in-flight 防重入、存储不可用退化、
旧查询迟到失效与恢复优先级等异步竞态断言（含初始化恢复代际、慢响应体重入两例回归）。

## 接口

| 方法与路径 | 行为 |
| --- | --- |
| `POST /api/claims` | 提交 `{asset, address, amount, request_id}`；成功返回 `{id, status:"queued", deduped}` |
| `GET /api/claims/{id}` | 查询申请，返回资产、地址、金额（`amount` 为提交单位精确整数，`amount_base` 为库存单位）、状态、`request_id`、`created_at`；已分批时附 `batch_id`、`tx_hash`、`batch_status`（同批成员返回同一交易哈希）；批次被明确拒绝/输入冲突时为 `batch_status:"rejected"` + `rejection_reason` |
| `GET /healthz` | 进程在线探针（liveness，architecture §7）：固定返回 `200 {"status":"ok"}`，不查 SQLite/钱包/节点、不触发发放、不暴露库存或内部状态；不代表可发币（readiness 未实现） |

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
- **重启与广播故障恢复（architecture §6）**：`batched` 与 `broadcast` 两种在途批次都先按
  持久化哈希向 mock RPC 查询，再按可核查结果处置——已确认就更新整批与成员（含“发送结果丢失
  但节点已接受/已确认”的 `batched` 批次）；已接受就转为或保持 `broadcast` 继续跟踪，不补发；
  明确拒绝或输入冲突记入终态标记 `rejected_at` + 原因，成员转 `failed`，原哈希、交易字节与
  输入占用全部保留供排查，绝不重新组批；**节点明确查无原哈希（`NotFound`）**才允许按退避间隔
  （`replay_base` 起、翻倍至 `replay_max`）重播**同一份存库字节**，退避期内短轮询不会重复提交；
  **状态查询超时/暂时不可用（`Unclear`）只记录证据并保持原状态、原哈希与输入占用**，继续按原哈希
  查状态，绝不因此重发。发送响应不明同样按原哈希对账。每次观测都记录在批次的
  `last_rpc_outcome`/`send_attempts`/`last_send_at` 证据列上。
- **迁移 `0003_sender_recovery.sql`**：给 `batches` 追加恢复证据列（`send_attempts`、
  `last_send_at`、`last_rpc_outcome`、`rejected_at`、`rejection_reason`）。不重建表、不改
  已应用迁移；终态拒绝用 `rejected_at IS NOT NULL` 标记，`status` 保留原值作证据。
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
（1 个 cWBTC 输入 vs 11 笔申请）时 10 笔成批、1 笔保留 `queued`；mock RPC 不确定时保留原哈希与占用。

发送器恢复 5 项（同文件，确定性模拟 RPC + 文件 SQLite，均通过关闭重开数据库、构造新发送器复现重启）：

| 测试 | 复现的窗口 | 关键断言 |
| --- | --- | --- |
| `restart_recovers_unsent_batch_via_spaced_replay` | 批次持久化后、发送结果未知即中止 | 退避期内不重复提交；退避后重播的是原存库字节（逐位相等）；最终整批 `confirmed`；全程只有一个批次、哈希与字节不改写、输入占用不翻倍 |
| `node_accepted_but_response_lost_recovers_without_resend` | 节点已接受但发送响应丢失后重启 | 恢复时先按哈希查询，直接采纳 `broadcast`，全程只发送过一次（不重发）；随后收敛 `confirmed` |
| `broadcast_lost_across_new_node_instance_replays_same_bytes` | 应用已标 `broadcast`，重启后连 mock 节点也是新实例、明确查无此哈希 | 保持 `broadcast` 继续跟踪、不重建交易；退避后用同一份字节对账并最终 `confirmed` |
| `status_timeout_never_replays_then_notfound_replays` | 状态查询持续超时（远过退避时间），随后节点恢复并明确返回查无 | 超时期间发送计数不增、状态/哈希/占用不变且证据留痕；只有明确 `NotFound` 才触发原字节重播并收敛 |
| `definite_rejection_and_input_conflict_are_terminal` | 明确拒绝 / 输入冲突（CKB 与 cWBTC 各一例） | 终态标记 + 原因保留；换成健康节点、退避过后也不会被当已确认、不会重新发放或重新组批；成员 `failed`，占用与字节保留，API 可见 `batch_status:"rejected"` 与原因 |

可复跑命令：

```sh
cd faucet
cargo test --offline --locked             # 全部 70 项（含新增 5 项配置/env 测试与 4 项多实例并发边界测试）
cargo test --offline --locked --test concurrency  # 双接单共享 SQLite 去重/限额、同库双发送器无重复批次/占用、超时原字节重播
bash scripts/bench-throughput.sh --evidence-out ../evidence/rerun-local.json  # 回环 HTTP 25/100/200 并发 + stub 双资产多实例压测
cargo test --offline --locked --test pudge_cwbtc                # cWBTC 实模式离线 10 项（代币找零/多输入/容量不足/前缀选批/占用跳过/钱包隔离/独立费上限/双资产接单/重启重播/索引滞后）
cargo test --test pudge_cwbtc restart_after_send_timeout  # 真实 cWBTC 引擎 + 本地 stub RPC：超时且查无后重启原库重播
cargo test --test pudge_cwbtc lagging_index  # 索引滞后时在途（broadcast/batched）批次不复用代币与普通 CKB 输入
cargo test --test sender                     # 发送器 10 项
cargo test --test sender restart_recovers    # 窗口 1：批次写入后未发送就中止
cargo test --test sender node_accepted       # 窗口 2：节点已接受但响应断掉
cargo test --test sender broadcast_lost      # 窗口 3：broadcast 后新节点实例查无
cargo test --test sender status_timeout      # 回归：超时永不重发，查无才重播
cargo test --test sender definite_rejection  # 拒绝 / 输入冲突终态
```

## 给下一单的扩展点

- 发送器恢复已覆盖重启重播与拒绝/冲突终态；真实 cWBTC 引擎另在本地 loopback stub RPC
  下覆盖「首次发送超时且节点查无 → 关闭重开同一 SQLite → 退避后按原字节/原哈希重播 → 确认」，
  以及「索引滞后仍返回已花费 cell 且不暴露找零 → 多批在途不复用代币/普通 CKB 输入 → 未占用库存耗尽后保持排队」。
  真实节点验证、备份恢复核对、输入冲突后的库存再投放、监控面板属后续任务。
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
