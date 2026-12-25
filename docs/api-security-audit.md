# API 安全审计与并发抗压评估（基础审计）

状态：只读审计 + 本地离线压测报告（**未修改业务代码**）。
代码基线：`origin/main` `c7a07cf`（任务分支已 `git fetch origin && git rebase origin/main`）。
审计对象：`faucet/` 服务（`main.rs`、`routes.rs`、`monitor_api.rs`、`static_files.rs`、`lib.rs` 接单/配额/DB、`sender.rs`/`pudge*.rs` 中与写入发放链路相关的部分）以及 `compose.yaml` / `.env.example` 的对外暴露与部署默认值。`faucet-ops` 是 CLI（不开 HTTP 端口），根目录 `src/main.rs` 是链上验证工具，均不在 HTTP 攻击面内。
范围约束：全程未向公网 Pudge RPC（`testnet.ckb.dev`）或线上实例（`faucet-new.nervos.org`）发送压测流量；压测只打 `127.0.0.1` 临时端口上的本地 release 二进制（`--features local-mock`，独立临时 SQLite，mock 引擎/节点不访问外部网络）。

---

## 修复落地状态（后续 PR 更新）

> 下文 §0–§5 保留的是审计基线 `c7a07cf` 的原始发现与压测数字（历史记录，其中代码行号/行为描述对应修复前）。**当前 PR 已落地修复如下**；修复后对比证据见 [`../evidence/task-6a3f7029a8-api-hardening-after-bench.json`](../evidence/task-6a3f7029a8-api-hardening-after-bench.json)（同一压测脚本 `faucet/scripts/api_security_bench.py`、同一台 macOS arm64 8 核机器、同口径 release `local-mock` 二进制）。

| 审计项 | 本 PR 处理 | 状态 |
| --- | --- | --- |
| §2.1 日志洪峰 + Docker 无日志轮转 | `compose.yaml` 内置 `json-file` `max-size: 50m, max-file: 3`（单容器日志上限 ~150 MB）；4xx 改为中间件单行 `info`（5xx 仍 `error`），handler 拒绝明细与 XFF 400 降为 `debug`；`/api/claims/{id}`、`/api/claims/history`、`/api/stats` 纳入低噪声路径 | **代码已修** |
| §2.1 `/api/stats` 无访问日志/安全头 | `/api/stats` 拆成独立子路由挂同一 `log_http_request` 中间件后 `merge`（不重复包装其他路由），`Cache-Control: no-store`、安全头与 debug 级访问日志齐全 | **代码已修** |
| §2.6 500 `detail` 泄露 sqlx 错误、`detail` 无界回显 | `Internal` 的 `detail` 固定 `"internal error"`；其余 `detail` 经 `sanitize_log_field(..., 256)` 限长并转义控制字符 | **代码已修** |
| §2.7 安全头与动态接口缓存头缺失 | 中间件统一给全部响应加 `X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: strict-origin-when-cross-origin`；`/api/*` 与 `/healthz` 加 `Cache-Control: no-store`（HTML 保持 `no-cache`、hash 资源保持 `immutable`） | **代码已修** |
| 请求体默认 2 MiB 偏大 | `POST /api/claims` 显式 `DefaultBodyLimit` 16 KiB，超限在进 handler 前返回 413 | **代码已修** |
| §2.2 写入洪峰与连接池 | **保持 sqlx 默认池参数（10 连接 / 30s 池等待超时）**：首轮尝试 `max_connections=32` + 10s 池超时在 Linux CI 的 200 并发扇出测试 `dual_intake_shared_sqlite_dedup_and_quota` 中反而因 64 个连接同时挤 `BEGIN IMMEDIATE` 触发超时 500，已撤回。写锁压力由入口 nginx 限流、16 KiB 提前拒包、低日志开销（400/429 日志字节降 56%）与发送器 RPC 超时兜底共同收敛 | **验证后保持默认池，靠入口限流与日志减负** |
| §2.3 IPv6 `/64` 轮换绕过单 IP 额度 | 新增 `quota_ip_key`：IPv6 按 `/64` 网络地址计额与存 `source_ip`，IPv4 与 IPv4-mapped IPv6 按规范地址；含 HTTP 层 `/64` 共享配额与跨 `/64` 隔离测试 | **代码已修**（注意：升级切换前已存的历史 IPv6 完整地址行不会重写，切换瞬间旧 IPv6 行的当窗计数不并入新 `/64` key） |
| §2.4 RPC 无超时、每次新建 client、无界串行故障扫描、跨资产 `?` 连坐、串行 reconcile、无慢 tick 保护 | 节点与索引器全部改用 `with_builder` 复用连接池 client（connect 10s、常规调用总超时 30s、冷启动创世块 120s），`PudgeNode::from_rpc` 返回 `Result` 不回退到无超时 client；CKB 与 cWBTC 候选扫描连续 3 次真正 RPC 故障早停（`dead` 成功响应重置连续计数，全 `dead` 且 0 RPC 错误返回正常无库存而非节点故障）；`build_batch` 错误按资产隔离记日志继续；`reconcile` 最多 5 路并发查 `get_transaction`、按 id 顺序串行落库；`run` 串行执行 `tick()` 不重叠 + `MissedTickBehavior::Skip`（**不做 timeout 取消 tick**，避免在途 `rpc_send` 广播完成但漏记 `send_attempts`/`last_send_at`）；并发 tick 下 `record_rejection` 限定在途状态且仅在批次转移成功时才置 `claims='failed'`，`note_outcome`/`note_send` 只更新在途批次 | **代码已修（含 K3.1 Pro 复核发现的竞争与误分类二次修复）** |
| §2.5 热重启重复拉 2.3MB 创世块 + 无优雅停机 | 新增 `<db>.pudge-cell-dep.json` 持久卷缓存（按钉死 `PUDGE_GENESIS_HASH` 键控 + **SHA-256 内容完整性校验**，篡改/损坏自动回源重写自愈，PID+纳秒临时文件原子写）；`main.rs` 接 `with_graceful_shutdown` 监听 SIGINT/SIGTERM，且**信号注册失败分支只记错误并永久 pending，绝不触发误停机**（含故障注入单测） | **代码已修（含复核发现的信号注册失败误停机与缓存篡改自愈二次修复）** |
| A3 `/api/stats` 公网防呆 | 默认仍为 `false`；新增 `faucet/deploy/nginx.conf.example` 在公网入口显式 `location = /api/stats { return 404; }` 并写清内网抓取方式（`MONITORING.md`） | **默认关闭 + 入口配置样例** |
| A2 / A4 ingress 限流、超时、连接数上限、TLS、XFF 覆盖、防火墙防直连 | 新增可直接套用的完整 `faucet/deploy/nginx.conf.example`：单 IP 限流（领取 10 r/s、API 30 r/s）**叠加全局兜底限流**（领取 50 r/s、API 500 r/s，防 IPv6 `/64` 轮换绕过原生 `$binary_remote_addr` key）+ 单 IP 连接数 40 / 全局 2000 连接兜底、header/body 超时 10s、`X-Forwarded-For $remote_addr` 覆盖防伪造、upstream keep-alive；README 与 `.env.example` 写明配套 `FAUCET_TRUSTED_PROXY_HOPS=1` 与防火墙要求 | **提供仓库内配置样例，线上部署需运维套用（原生 nginx 若需按 IPv6 `/64` 单独 key 限流需 Lua/njs）** |
| 应用内是否加 IP 令牌桶限流 | **刻意不加在 Axum 进程内**：限流放在 ingress 后，4xx 在到达 Axum/SQLite 前就被拦下且不消耗池连接；进程内再维护一份 IP 限流状态反而增加内存面与代理口径耦合 | **由 nginx 样例承担** |

> **后续跟进（sighash cell dep 钉死常量）**：上表 §2.4/§2.5 与下方缓存自愈记录保留 PR #24 当时的历史实现。后续小 PR 已将服务 sighash `cell_dep` 直接钉死为常量（`0xf8de…5d37#0` `dep_group`，由 `PUDGE_GENESIS_HASH` 唯一决定，并有离线测试（校验真实创世头哈希 + tx[1] 对该头 `transactions_root` 的 CBMT 归属证明后，`DefaultCellDepResolver` 解析结果 == 常量）锁定），删除了 `<db>.pudge-cell-dep.json` 缓存文件、SHA-256/临时文件 rename/自愈逻辑和 `GENESIS_RPC_TIMEOUT`（120s）；启动与广播前的实时 chain + 创世哈希门禁保持不变，冷启动与热重启均不再下载创世块。

**刻意不改、保持兼容的项（说明理由）**：
- `GET /api/claims/{id}` 响应保留 `request_id`：它是 `faucet/README.md` 已公开文档化字段，外部脚本可能用它对账；审计已分析 UUIDv4 不可猜、已建单后重放不改状态不重复发币，泄露风险可忽略，删字段的兼容代价大于收益。`rejection_reason` 同理保留（前端失败原因展示依赖 `app.js:1358`，且已做 `escapeHtml`）。
- `occupied_outpoints` **未按批次状态过滤**：实施时发现 `tests/pudge_cwbtc.rs` 专门锁定“即便批次 `confirmed` 且索引器仍列出该 cell，`input_occupancies` 有占用记录就绝不复用”——这是防索引滞后与链重组重花的刻意防线，保留全量占用记录（仅补了查询失败时的 `warn!` 可见性，主键兜底不变）。
- CKB 全局额度策略未改默认值：是否增设 CKB 全局 24h 硬顶属于产品策略变更（会影响活动高峰正常开发者），本次只修掉 IPv6 轮换绕过与入口请求速率限制；若后续要防“多源薅空测试 CKB 热钱包”，产品确认后再加一个全局 24h 上限参数即可。

**修复前后本地同口径对比（单台共享开发机，含客户端 GIL 波动，供方向参考）**：

| 指标 | 修复前 | 修复后 |
| --- | --- | --- |
| 429 洪峰日志行数 / 请求 | 2.0（两行 WARN） | **1.0**（一行 INFO） |
| 400 洪峰日志行数 / 请求 | 2.0（两行 WARN） | **1.0**（一行 INFO） |
| 400 洪峰单请求平均日志字节（`RUST_LOG=faucet=info`） | 359.0 B/req | **158.0 B/req**（-56%） |
| 4xx 洪峰在 `RUST_LOG=faucet=warn` 下的日志字节 | 全量 2 行 WARN/req | **0 字节** |
| `GET /api/claims/history`（默认）c20 RPS（p95） | 3,968（7.7ms） | **5,552**（5.3ms） |
| `GET /api/claims/{id}` c20 RPS（p95） | 9,434（4.8ms） | **11,992**（3.6ms） |
| `POST /api/claims` 多源并发（c25–c500）错误率 | 0%（全 200） | **0%（全 200，0 个 5xx）** |
| `/api/config` 等动态 GET 的 `Cache-Control` | `null` | `no-store` |
| 500 `detail` | 原始 sqlx 错误文本 | `"internal error"` |

（注：修复前报告中的 3 MiB body 413 在修复后仍返回 413，但因服务端在收满 body 前即拒绝并关闭连接，超大包发送端可能观察到 BrokenPipe/early close——这是早拒绝的正常现象；16 KiB 边界已由 Rust 测试用 32 KiB body 精确断言 413。压测证据 JSON 中超限 body 用例字段为 `oversized_20kib_body_status`（20 KB 请求体），值为 413。）

### K3.1 Pro 独立复核与二次修复记录

首轮修复 PR 提交 CI 全绿后，邀请独立 reviewer（**Sentinel**，只读权限，模型 **Kimi K3.1 Pro** `pi/kimi-coding/k3.1-pro`，`xhigh` 推理档）审查 PR #24 head。其首轮结论为 **Request changes**（明确未发现远程双花/双发/私钥泄露 Blocker），提出 1 项 High、若干 Medium 与 Low 项；leader 逐条对照源码核实后全部落地修复并补充确定性回归测试：

| K3.1 Pro 发现 | 二次修复与验证 |
| --- | --- |
| **H1**：`api_security_bench.py` 继承全部 `os.environ`，环境污染 `FAUCET_REAL_CKB=true` + 有效 secrets/RPC 时 `sender=True` 场景可能启动真实 sender 广播测试 CKB；`FAUCET_NO_SENDER=true` 也会使 sender 场景名不副实 | 三重防线：① 子进程环境剥掉全部继承 `FAUCET_*` 并显式钉死 `FAUCET_REAL_CKB=false` / `FAUCET_REAL_CWBTC=false` / 与场景一致的 `FAUCET_NO_SENDER`（同时对非 local-mock 生产二进制 fail-closed 拒启动）；② 返回前硬断言 `/api/config` 为 `mode=="mock"` 且 `network=="local-mock"`（代码中 `as_str()` 的 mock 值是 `"mock"`，复核稿笔误写成 `"local-mock"`，已按源码核实修正），不符立即杀子进程、不放任何压测流量；③ 证据 JSON 记录每次启动验证过的 `verified_service_modes` 与 `mock_sender_verified` 批次数。新增 `--self-test-env` 污染环境回归测试与生产二进制拒跑实测，并重跑净化后的 after-bench 证据。默认 `--out` 改到临时目录避免误覆盖基线证据；超限 body 字段改名 `oversized_20kib_body_status`。 |
| **M1**：并发 tick 下 `record_rejection` 只查 `rejected_at IS NULL`，旧 `Rejected→NotFound` 晚到可给已 `confirmed` 批次盖上 `rejected_at`，造成 `status=confirmed` 与 `batch_status=rejected` 矛盾；`note_outcome`/`note_send` 无条件覆盖证据 | `record_rejection` 加 `status IN ('batched','broadcast')` 守卫，只有批次转移行数==1 才在同一事务置 `claims='failed'` 并计入 `report.batches_rejected`/错误日志，返回 `bool`；`note_outcome`/`note_send` 也限定在途状态。新增确定性交错测试（B 阻塞旧 `tx_status` → A 完成 Confirmed → 放行 B 旧 `Rejected`+recheck `NotFound`）断言批次仍 `confirmed`、无 `rejected_at`、API `batch_status=="confirmed"` 且 `rb.batches_rejected==0`。 |
| 候选扫描把成功返回的 `dead` cell 不当成“非 RPC 故障”（不重置连续计数），导致 `err→dead→err` 交错误判连续 3 次；全 `dead` 且 0 RPC 错误也报 `NodeUnavailable` | CKB/cWBTC 循环改为 `dead`/不匹配成功响应也重置 `consecutive_rpc_errors=0`，另计 `total_rpc_errors`；`verified` 为空时仅当确有 RPC 错误才报 `NodeUnavailable`，纯全 dead 走正常 `Ok(None)` 库存不足排队。两引擎均补“交错 error/dead 不提前中止（调用次数==7）”与“全 dead 返回 `Ok(None)`（调用次数==N）”非恒真测试。 |
| `tick()` 外层 `timeout(180s)` 取消未来时不能停止 `spawn_blocking` 中已开始的 `rpc_send`（可能已广播但漏记 `send_attempts`/`last_send_at`），破坏退避语义 | 移除对 `tick()` 的 timeout 强杀取消（`TICK_TIMEOUT` 删除），保留 `MissedTickBehavior::Skip` 并让发送循环严格串行执行 `tick()`、绝不自我重叠；时长由单次 RPC 30s 硬超时 + 连续故障 3 次早停约束。新增 `poll_interval=5ms` 快于 `tx_status=60ms` 的 `run()` 测试，断言并发在途查询峰值恒为 1。 |
| `shutdown_signal` 的 `if let Ok` / `let _ = ctrl_c().await` 在信号注册失败时分支立即完成，`select!` 误判为收到停机信号导致服务启动即退 | 抽成可注入的 `shutdown_signal_from`：任何信号注册/接收 `Err` 只记 `error!` 并永久 `pending`，另一信号仍可触发停机。补故障注入单测（双 Err 超时 pending、单 Err+单 pending 不停机、单 Err+单延迟 Ok 正常停机）。 |
| cell-dep 缓存只比 `genesis_hash` 字符串：同 genesis 的合法 JSON 篡改 `cell_dep` 会造成缓存中毒持续组批失败且不自愈 | 缓存加 `sha256` 内容完整性校验字段，严格匹配 `PUDGE_GENESIS_HASH` 与校验和，篡改/损坏自动回源重写健康缓存；tmp 名加纳秒后缀。二进制测试第 5/6 步分别覆盖“改 `genesis_hash`”与“只改 `cell_dep.out_point.tx_hash` 不改 `sha256`”均回源并恢复正确 dep。另将 `PudgeNode::from_rpc` 改为返回 `Result`，删除出错时回退到无超时 `CkbRpcClient::new` 的分支。 |
| nginx 样例 `$binary_remote_addr` 对 IPv6 按 128 位地址计 key，IPv6 `/64` 轮换可绕过入口单 IP 限流 | 样例增加常量 key 的全局兜底 `limit_req`（领取 50 r/s burst 200、API 500 r/s burst 1000）与全局 `limit_conn`（2000），与单 IP 限流同时生效（两个都放行才通过），并在注释说明原生 nginx 的 IPv6 `/64` key 限制与调参方法。 |
| 审查边界说明：Sentinel 环境只有 read/grep 工具无 shell，未独立执行 `git diff` | leader 已执行 `git diff --stat origin/main..HEAD` 独立核对 diff 范围（全部限于 `faucet/` 代码/测试/脚本/部署样例/文档与审计证据、`.gitignore`，无越界改动）。 |

二次复评结论：K3.1 Pro 对新 head 逐项读码确认 7 项全部“已修复”，给出 **Pass with non-blocking suggestions**（无 Blocker/High/Medium 残留；当时 GitHub CI 正在跑，随后新 head CI 4/4 全绿）。其后的可选 Low 收尾也已一并吸收：`note_outcome`/`note_send`/`mark_broadcast` SQL 增加 `AND rejected_at IS NULL` 排除终态拒绝批次（`mark_broadcast` 仅在批次实际转移时更新成员）；RPC 超时单测强化为桩 sleep 3s、150ms 超时断言 `elapsed < 1.5s`（超时失效必然 >3s 失败）；nginx 全局 API 兜底从 200 r/s 调至 **500 r/s（burst 1000）**（按活跃轮询标签 ~0.72 RPS/个换算约支撑 ~700 个同时未结申请轮询标签，或上万纯历史浏览标签，样例注释附换算说明）。

K3.1 Pro 同时确认的正向结论：单层 nginx `X-Forwarded-For $remote_addr` 覆盖与 `FAUCET_TRUSTED_PROXY_HOPS=1` 右数逻辑一致、location 正确继承 server 级 header、普通页面轮询远低于限流阈值；未修改工作区与 GitHub 状态。

---

## 0. 结论速览

1. **整体安全底子不错，API 面小且收敛**：默认只有 5 个 HTTP 路由（`POST /api/claims`、`GET /api/claims/history`、`GET /api/claims/{id}`、`GET /api/config`、`GET /healthz`）+ 静态页；`/api/stats` 默认关闭。SQL 全参数化、`source_ip` 不外泄、日志字段做了控制字符转义与截断、JSON body 默认上限 2 MiB、无 CORS 放行、无 Cookie 鉴权（CSRF 无借力点）、容器默认绑 `127.0.0.1` 且非 root + `cap_drop: ALL` + `no-new-privileges`、私钥只从 0600 文件挂载且不写日志、SQLite 写事务做了取消安全处理（`WriteTx`）。
2. **需要隐藏/限制公网访问的接口：只有 `GET /api/stats`**。它默认已关闭（`FAUCET_STATS_ENABLED=false`），开启后挂在主路由中间件之后（实测**不打访问日志**）、无鉴权、暴露队列积压与最老等待时长。公网保持 `false` 或在 ingress 拒绝即可。其余只读接口**不建议靠"隐藏"处理**：`/api/claims/history`、`/api/claims/{id}`、`/api/config` 都是页面正常功能直接依赖的，藏了页面就坏；`/healthz` 不查库不碰 RPC、泄露面几乎为零（公网藏它在 ingress 层做也不影响容器内 Docker healthcheck，只会让网页页脚健康指示显示异常，不影响领取）。
3. **只读 API 并发：扛得住，余量较大**。HTTP handler 全部只读内存或本地 SQLite（**零链上 RPC 调用，不会被刷接口放大到 `testnet.ckb.dev`**），WAL 下读写互不阻塞，`history` 有 keyset 索引分页且 `limit ≤ 50`。本地实测 `history`（默认 20 条）约 **3,970–4,060 RPS**、`{id}` 约 **8,200–9,400 RPS**，100% 200；后台发送器同时写库时 `history` 仍有 ~3,740 RPS。按前端轮询频率折算，1,000 个同时挂着活跃申请的用户（约 667 RPS `{id}` + 50 RPS history）只占实测能力的零头。
4. **写入 API 并发：正常并发完全没问题，但抗"恶意洪峰"没有护栏**。正常多源领取在本机实测 c25–c500 全部 200（**0 个 500 / 0 个 `SQLITE_BUSY`**），TPS 平台期约 **2,900–3,100 提交/s**（瓶颈是 SQLite 单写者 + `synchronous=FULL` fsync，不是 CPU）；并发从 100 升到 500 时 TPS 不再涨、只是排队延迟变长（p50 26ms → 142ms）。
   真正危险的不是"正常用户多"，而是下面四件事叠加后**可用性/防薅失控**：
   - **日志洪峰打满磁盘（最高优先级）**：应用没有任何 HTTP 请求级限流/并发限制/超时中间件；`/api/claims` 的 400/409/429 每个请求产生 **2 行 WARN 日志**，404 扫描也记 `WARN`；`compose.yaml` **没配 Docker 日志轮转**（默认 `json-file` 无限增长）。实测 5 秒 429 洪峰写 8.89 MB（满速折合 ~153 GB/天）、400 洪峰写 14.78 MB（满速折合 ~255 GB/天）；即便持续每秒 200 个无效请求，一天也写数 GB。磁盘写满 → SQLite `SQLITE_FULL` → 全站停摆。
   - **429 也要抢全局写锁**：业务额度检查在 `BEGIN IMMEDIATE` 里面（`lib.rs:424,455,529`），超额请求不消耗额度但仍每次拿写锁查 2–5 次 `SUM/COUNT` 再回滚。本机快盘下没打出问题，但慢云盘上多源洪峰会把写锁排队拖过 `busy_timeout=5s`，让正常用户也吃到 500。
   - **IP 额度易绕过 + CKB 无全局硬顶**：`source_ip` 按完整 IP 计额（IPv6 用户可用 `/64` 轮换海量 IP）；地址生成零成本；CKB 只有单地址月限与单 IP 24h 限、**没有全局上限**，cWBTC 全局 200 笔/24h 也可被多源 IP + 新地址几秒内抢光。测试币不值钱，但主要攻击动机（捣乱、让别人领不到）完全成立。另外 `FAUCET_TRUSTED_PROXY_HOPS` 配错后果很严重：反代后忘了设 → 全站共享一个 IP 额度（全站每天一共 60 万 CKB，两笔 30 万就集体 429）；设了但存在直连绕过路径 → `client_ip` 不校验 `peer` 是否为可信代理，`X-Forwarded-For` 随便伪造。
   - **接单 200 ≠ 发币能跟上（后台发送器脆弱点）**：`ckb-sdk 5.1.0` 的 `CkbRpcClient::new` 用 `reqwest::Client::new()`，**无超时**；`Sender::run` 单循环串行 `await` `tick()`，`reconcile` 逐批次串行查状态、组批前逐候选 cell 串行调 `get_live_cell`（每次新建 client 重新 TLS 握手）。一次半开连接挂住就可能让整个发送循环无限停住，而 `/healthz` 照样 200（无 readiness）。另外每次启动先下载 2.3 MB 创世块（公网实测 51–68s）才绑定 HTTP 端口，导致每次重启全站连不上约 1 分钟。

按"测试网、攻击利益低、主要是防无聊捣乱和基本稳健"的定位，**最划算的做法是先在 ingress / Compose 层做零代码加固（A 档），再挑几个半天内的小代码改动（B 档）**，不需要换 PostgreSQL、不需要引入复杂网关或鉴权体系。

---

## 1. API 清单与"是否需要隐藏"逐项结论

| 接口 | 默认开放 | 请求路径是否碰链上 RPC / 钱包 | 返回内容要点 | 前端是否依赖 | 结论与理由 |
| --- | --- | --- | --- | --- | --- |
| `POST /api/claims` | 是 | 否（纯参数校验 + SQLite `BEGIN IMMEDIATE`） | `{id, status, deduped}` | 是（提交领取） | **必须保留公开**。写入入口不能藏；靠 ingress 限流 + 现有业务额度保护。 |
| `GET /api/claims/history` | 是 | 否（SQLite，keyset 分页，`limit` 钳制 1–50） | 完整 `address`、金额、`status`、`batch_status`、`tx_hash`、时间；不含 `source_ip`/`request_id`/`rejection_reason` | 是（领取记录面板，20s 刷新首页） | **保留公开**。地址全量公开、展示全部状态都是已确认的产品决策（`docs/global-claim-history-design.md` §7），且地址/tx 链上本就公开。唯一注意：它是批量拉取历史最省事的通道（1 次 50 条、无速率限制），用 ingress 限流即可；代码本身索引扫描很便宜。 |
| `GET /api/claims/{id}` | 是 | 否（主键查 `claims` + 可选主键查 `batches`） | 比 history 多 `request_id`、`batch_id`、`rejection_reason`；**不含 `source_ip`** | 是（1.5s 轮询 + 刷新恢复会话，`app.js:1600,1631,2194`） | **不能隐藏**（藏了状态查询就坏）。`id` 自增可枚举，天然等于公开详情。字段收敛（低优先级）：① `request_id` 前端从 GET 响应里根本不用（`app.js` 只用本地 `uuid()` 生成的那一份），可从响应删掉，对齐设计稿"request_id 不对外"；但注意它的实际风险很低——UUIDv4 不可预测，且已存在的 `request_id` 即使被他人知道，重放相同参数只返回 `deduped:true`，改参数只返回 409，不会改地址、不会多发币。② `rejection_reason` 前端在用（`app.js:1358`），内容是原始节点报错/复核文本（`routes.rs:455`），属于运维证据外露，可后续映射成简短公开原因、详细原因只留库/日志。 |
| `GET /api/config` | 是 | 否（内存字段） | `mode`（`pudge-real`）、`network`（`ckb_testnet`）、`explorer`、`assets` | 是（页面初始化必调） | **保留公开**，无敏感信息。 |
| `GET /healthz` | 是 | 否（固定 JSON，不碰 DB） | `{"status":"ok"}` | 页脚一次性探测（失败只改页脚文案，不阻断领取）；Docker healthcheck 在容器内 `curl 127.0.0.1:3000/healthz` | **保留公开最省事**，几乎零泄露且日志为 `debug!`（默认配置不输出）。如果坚持公网隐藏，在公网 ingress 拒绝 `/healthz` 也**不会影响 Docker 健康检查**（容器内回环执行），只是网页页脚健康指示会显示异常（不影响领取，`app.js:665-672,545-550`）。 |
| `GET /api/stats` | **否**（`FAUCET_STATS_ENABLED=true` 才注册） | 请求时不查库（只读进程内 `RwLock` 缓存；后台每 15s 跑一次聚合 SQL） | 各资产 `queued/batched/broadcast` 的数量和 `oldest_at` | 否（纯运维指标） | **唯一建议对公网隐藏/限制的接口**。理由：① 纯运维监控信息，暴露队列积压与消化速度，方便挑服务卡住时下手；② 无鉴权，若 ingress 全路径转发就会公开；③ `main.rs:212-213` 先建路由（`.layer(log_http_request)`）再由 `monitor_api::attach` 追加路由，**实测 `/api/stats` 不经过访问日志中间件**，被打也不留访问日志。默认 `false` 已满足隐藏；开启时务必在公网 ingress 拒绝该路径（含防 ALB 直连绕过），监控走内网/本机/SSH 隧道拉取。 |
| 静态页与资源 `/`、`/assets/app.<hash>.css\|js`、`/app.css`、`/app.js`、`/favicon.ico` | 是 | 否（编译期 `include_str!` 内嵌，不读文件系统路径） | HTML/CSS/JS；hash 资源 `immutable` 缓存，`/` 为 `no-cache` | 是 | **保留公开**。无路径穿越风险。缺基础安全响应头（见 §2.7），建议在 ingress 加。 |
| 旧站兼容 `/claim_events` 等 | 未实现（404） | — | — | 否 | 不存在遗留隐藏接口。`pudge_stub` example 有 `/__control`，但只在 `local-mock` feature 编译、默认绑 `127.0.0.1:18114`，不进 release 镜像（`Dockerfile` 只构建无 feature 的 `--bin faucet`），线上无需处理（不要手动把它 `--addr 0.0.0.0` 暴露即可）。 |

补充观察（低优先级）：动态 GET API（`/api/config`、`/api/claims/history`、`/api/claims/{id}`、`/healthz`）都**没有显式 `Cache-Control`**（实测为 `null`）。目前响应也没带 `ETag`/`Last-Modified`，主流浏览器一般不会启发式缓存，但为防中间代理缓存策略差异，建议给动态查询显式加 `Cache-Control: no-store`（`/api/config` 可加短 `max-age=5` 或保持 `no-store`）。

---

## 2. 基础安全发现（按测试网实际威胁模型排序）

威胁模型说明：测试币没有现金价值，主要风险不是"盗币牟利"，而是**① 把服务搞挂（磁盘满、写锁卡死、发送器停摆、重启不可用）；② 薅空热钱包测试币或抢光全局额度让真实开发者领不到；③ 配置失误导致全站限流失灵或全部误伤**。

### 2.1【高 · 可用性】无请求级限流/超时护栏 + 每个 4xx 双份 WARN 日志 + Docker 日志无轮转

- **代码事实**：
  - `faucet/Cargo.toml` 未直接依赖 `tower-http`（`Cargo.lock` 里虽有传递依赖 `tower-http 0.6.11`，但代码未使用）；`main.rs:221` 直接 `axum::serve(...)`，没有 `RateLimitLayer` / `ConcurrencyLimitLayer` / `TimeoutLayer` / 连接数上限。慢速连接（Slowloris）与突发并发完全依赖外层 ingress 兜底，而代码和 compose 注释只笼统写了"在 ingress 终止 TLS / 配访问控制"，没给限流配置样例。
  - 好消息：`axum::Json` 默认 `DefaultBodyLimit` = 2 MiB，实测 3 MiB body 返回 **413**，`text/plain` POST 返回 **415**。
  - `routes.rs:99-158` `log_http_request` 把 `status >= 400` 一律记 `warn!`（含公网扫描器每天自动扫来的 404）；`submit_claim_handler` 对校验失败、配额超限等又各自 `warn!` 一次 → **`/api/claims` 的每个 400/409/429 都写 2 行 WARN**。
  - `/api/claims/{id}`（1.5s 轮询）与 `/api/claims/history`（20s 刷新）不在 `is_low_noise_path`（`routes.rs:95`）里，全部按 `INFO` 写日志。
  - `compose.yaml` / `compose.dual-asset.yaml` **均无 `logging:` 配置**，Docker 默认 `json-file` 驱动不轮转。
- **本地实测放大效果**（默认 `RUST_LOG=faucet=info`，stdout 重定向到文件）：
  - 429 洪峰（单 IP 超额后 40 线程、每次新地址+新 `request_id`）：5 秒处理 21,541 个 429，写 **43,082 行（精确 2.0 行/请求）、8,887,872 字节**，折合满速持续 **~1.78 MB/s ≈ 153.6 GB/天**。
  - 400 洪峰（50 并发无效地址）：RPS ~8,021，也是 **2.0 行/请求**，5 秒写 **14.78 MB**（满速折合 ~255 GB/天）。即便只以 100 req/s 慢速持续刷，每天也写 **~3.1 GB**。
  - 对照实验把 `RUST_LOG` 调成 `faucet=error` 后，同样 400 洪峰 5 秒日志写入为 **0 字节**，说明日志量完全由 4xx 日志策略决定（本地写文件未瓶颈化 RPS，但 IO/磁盘容量会）。
  - 正常流量角度：1,000 个挂着活跃申请同时可见的浏览器标签页，仅 `{id}` 每 1.5s 一次的 INFO 访问日志就约 670 行/秒（十几 GB/天量级）。
- **影响**：磁盘写满后 SQLite 写事务报 `SQLITE_FULL` 失败，容器/宿主其他服务也受牵连；另外海量 WARN 会让运维真正需要看的拒绝/异常日志被淹没（扫描器 404 和攻击 429 全是 WARN，信噪比低）。

### 2.2【中高 · 写入并发】额度检查在写事务内，429/冲突也占用全局写锁

- `submit_claim` → `WriteTx::begin`（`BEGIN IMMEDIATE`）→ `claim_work`（先按 `request_id` 查重，再 `check_quota` 跑 2–5 个 `SUM/COUNT` 聚合）→ 成功 `COMMIT` / 失败 `ROLLBACK`（`lib.rs:424-620`）。
- 正面效果：**正确性极好**。写事务串行化保证了多实例共享同一 SQLite 时额度精确不超发、`request_id` 幂等精确去重（既有 `tests/concurrency.rs` 与本机压测均验证）。
- 代价与边界：业务额度≠速率限制。被拒绝的请求照样拿写锁。连接池用 sqlx 默认 `max_connections=10`、`acquire_timeout=30s`（已在 `sqlx-core-0.8.6/src/pool/options.rs:151,160` 核对，`lib.rs:277` `SqlitePoolOptions::new()` 未覆盖），SQLite `busy_timeout=5s`、`synchronous=FULL`（`lib.rs:277-285`）。
- 本机实测（NVMe、release）：429 洪峰 ~4,000 RPS 下，并发的正常新 IP 领取仍 300/300 成功、p95 19.3ms；正常多源写入 c500 时最慢一笔 2.16s，未触 5s `busy_timeout`，0 个 500。
- 风险条件：当服务器磁盘 fsync 较慢（云盘/容器 overlay 盘 fsync 高时，写 TPS 上限 = 1/单次 fsync 延迟会显著低于本机）或持续多源写入到达率 > 写锁提交吞吐时，排队超过 5s 的事务会报 `SQLITE_BUSY` → HTTP 500；池耗尽超过 30s 也会返回 500。因此**ingress 限流是真正保护正常用户的闸门**，不能指望业务 429 充当限流器。

### 2.3【中 · 防薅/防挤占】IP 与地址额度可被轮换绕过；`TRUSTED_PROXY_HOPS` 配错双向翻车

- **IPv6 `/64` 轮换**：`source_ip` 存完整 `IpAddr` 字符串（`lib.rs` insert `source.to_string()`），`idx_claims_ip_time` 也按完整 IP。拥有一个 IPv6 `/64` 的攻击者（VPS/隧道常见配置）可每次换源 IP，绕过 cWBTC 60s IP 冷却、30 次/IP/24h、CKB 600,000 CKB/IP/24h。
- **地址额度零成本复制**：CKB 资产接受 `parse_pudge_address` 支持的多种 lock（`code_hash` 任意 32 字节、`hash_type` 可为 data/type/data1/data2），不要求链上已存在或有余额。攻击者本地随机生成新私钥/地址即得新额度（每地址月 30 万 CKB）。
- **全局敞口**：
  - CKB 无全局每日硬顶，多源 IP + 新地址可把热钱包 CKB 领空（钱不值钱，但其他开发者领不到）。
  - cWBTC 有全局 200 笔/24h 硬顶，但可被 200 个不同源 IP + 200 个新地址在很短时间内抢光（60s 冷却按 IP、10min 冷却按地址，都被轮换绕过），导致后续 24h 全局 429。同时每个 cWBTC 输出还带走 200 CKB 容量与手续费。
- **`FAUCET_TRUSTED_PROXY_HOPS` 部署陷阱**（`client_ip` 在 `routes.rs:196-216`，README §5 有说明但默认配置容易踩）：
  - 默认 `0`。`compose.yaml` 默认只把宿主机端口绑到 `127.0.0.1` 并提示用 ingress 终止 TLS。若运维架了 nginx/反代转发到 `127.0.0.1:3000` 而保持 `hops=0`，所有请求的 `peer_ip` 都是反代 IP → **全站共享一份 IP 额度**：CKB 全站 24h 合计 600,000 CKB（两笔 30 万后所有人 429），cWBTC 全站 60s 只能领 1 笔。
  - 若设为 `hops>=1` 但存在绕过代理直连后端的通路（例如误把容器端口发布到 `0.0.0.0`、或 ALB 直连地址泄露），`client_ip` 只从右数 `hops` 项取 XFF、**从不校验 `peer` 是否属于可信代理 IP**，客户端自带 `X-Forwarded-For` 即可任意伪造计额 IP。

### 2.4【中高 · 发放链路可用性】RPC 无超时 + 串行轮询/逐 cell 预检 + 跨资产错误连坐

HTTP 接口本身不调 RPC，所以这些不会直接拖慢 HTTP 响应线程，但决定了**写入的 200 `queued` 最终能不能变成链上付款**：

1. **RPC 客户端无超时**（已在本地 cargo registry `ckb-sdk-5.1.0/src/rpc/mod.rs:261-267` 核实）：`CkbRpcClient::new` 用 `reqwest::Client::new()`，默认无 request/connect timeout。
   - `PudgeNode::send_transaction` / `tx_status`（`pudge.rs:855-883`）每次调用都新建 `CkbRpcClient`（不复用 TCP/TLS 连接池），`send_transaction` 前还要 `verify_network` 额外做 2 次 RPC（`get_blockchain_info` + `get_block_hash(0)`）。
   - `sender.rs` 的 `run`（611）单循环 `interval.tick().await; self.tick().await`；`reconcile`（294）对所有未结批次 `for b in pending { rpc_status(...).await }` **逐个串行 await**；`rpc_send`/`rpc_status` 虽放进了 `spawn_blocking`（正确避免了卡死 HTTP tokio worker），但**一旦某次 RPC 因半开连接永不返回，`tick()` 永远不结束，后续所有组批/广播/确认全部停摆**，直到进程重启。期间 HTTP 照样 200 接单、`/healthz` 照样 200（纯 liveness，无 readiness），队列只进不出。
2. **每轮组批逐候选 cell 调 `get_live_cell`**：`PudgeEngine::live_cells` + `verify_input_live`（`pudge.rs:453-546`）和 `PudgeCwbtcEngine::live_candidates`（`pudge_cwbtc.rs:583+`）对全部未占用候选 cell 串行做 `get_live_cell`（公网 RPC 单次 p50 ~1.3s），每次都新建 client。热钱包未占用 cell 越多，单轮 RPC 次数和耗时线性放大（`docs/pudge-online-load-test-plan.md` §2.2 也已指出"4–10 枚适中面额是甜点位，100+ 碎 cell 反而拖慢"）。
   - 外部可触发的放大：热钱包地址在链上和启动日志里公开，任何人都可以给它发小额粉尘 cell；甚至**直接拿热钱包地址当收款地址提交 `POST /api/claims`**（当前校验不禁止 `address == hot_wallet`），领出的 10,000 CKB 又会变成热钱包的新 cell（同时等额扣掉库存，仅增加 cell 数量碎片度）。这不需要高深技术就能让 `live_cells` 列表变长。不过单笔领取受月/IP 额度约束，纯外部打粉尘需要攻击者自己先有一定测试币成本，属于"低成本慢速恶化"而非一键秒杀。
3. **跨资产错误连坐**：`Sender::tick`（`sender.rs:273-290`）循环内 `self.build_batch(asset, &mut report).await?` 用 `?` 传播错误——若 CKB 组批返回 `Err`（例如 `FeeTooHigh` 或所有候选 cell liveness 校验失败报 `NodeUnavailable`），同一 tick 后面的 cWBTC `build_batch` 会被直接跳过。
4. **`occupied_outpoints` 全量历史读取**（`pudge.rs:730-742`）：每次组批都 `SELECT tx_hash, output_index FROM input_occupancies`（无任何 `WHERE`，含早已 `confirmed` 的历史批次），在 Rust 里格式化成 `HashSet<String>`。随运行时间推移这张表只增不减，每次组批都要全量读出并构造字符串集合（虽因后面 `get_live_cell` 检查会滤掉已花 cell 而不会双花，但内存/CPU/DB 读取随时间线性膨胀）。注意 `.unwrap_or_default()` 在 DB 读失败时返回空集——最终仍由 `input_occupancies` 主键在 `persist_batch` 兜底防双花（防御纵深有效）。

### 2.5【中 · 部署可用性】重启先拉创世块再绑端口（~1 分钟全站不可达）+ 无优雅停机

- `main.rs` 先 `PudgeRealEngine::connect`（126 行）再 `TcpListener::bind`（214 行）。`PudgeInner::connect`（`pudge.rs:424-430`）每次启动调用 `get_block_by_number(0)` 下载约 2.3 MB 创世块 JSON 并解析 `DefaultCellDepResolver`。既有实测在公共 RPC 上耗时 **51.1–67.7 秒**（`docs/pudge-concurrency-throughput-benchmark.md` §4.3）。
- 后果：每次 `docker compose up -d` 升级、改配置重启、崩溃自动拉起，都有约 **1 分钟连 TCP 都连不上**（静态页、`/healthz` 全部 connection refused）；`restart: unless-stopped` 在 RPC 抖动导致启动失败退出时也会反复经历这个慢启动。恢复监听瞬间还可能迎来重试惊群。
- `sighash` 的 cell dep 是由**已钉死创世哈希的 Pudge 创世块**决定的固定常量，本质上不需要每次从网上下载 2.3 MB JSON（可以先钉死常量并保留本地缓存/校验选项，`faucet-ops` 已有 cell dep cache 做法）。
- `axum::serve`（`main.rs:221`）未配 `with_graceful_shutdown`：Rust 进程未装 SIGTERM handler 时收到 `docker compose stop` 的 SIGTERM 会立即终止，没用上 `stop_grace_period: 30s`（在途 HTTP 请求直接断连；好在本侧有幂等 `request_id`、取消安全 `WriteTx` 与先持久化再广播，数据与资金状态不会坏，只是客户端需要重试）。

### 2.6【低 · 信息泄露】500 `detail` 回显原始数据库错误，`InvalidRequestId` 回显未截断输入

- `routes.rs:173-186` `error_response` 对所有错误统一 `json!({"error": code, "detail": err.to_string()})`：
  - `SubmitError::Internal(e)`（`#[error(transparent)]`）会把原始 `sqlx::Error` 文本放进 `detail` 返回给未认证客户端，例如 `error returned from database: (code: 5) database is locked`、约束名或连接池超时信息。不含私钥，但泄露后端内部实现与运行状态细节，建议 `Internal` 的 `detail` 固定为 `"internal error"`（原文已进服务端 `error!` 日志）。
  - `InvalidRequestId(String)` 在 `request_id` 超长（>128 字节）时报错，`detail` 会把整段超长 `request_id` 原样回显（上限受 2 MiB body 限制，响应体积被放大近 1 倍）。日志里已用 `sanitize_log_field` 截断到 128 字符，HTTP `detail` 同样截断即可。

### 2.7【低 · Web 加固】安全响应头缺失

实测 `GET /` 响应不含 `X-Content-Type-Options`、`X-Frame-Options` / CSP `frame-ancestors`、`Referrer-Policy`、`Strict-Transport-Security`。本站无 Cookie、无登录会话、XSS 面极小（地址只允许 bech32 字符集、动态文本均走 `escapeHtml`，`rejection_reason` 在 `app.js:1359` 也做了 `escapeHtml`），所以风险低；在 HTTPS ingress 统一加 `nosniff`、`frame-ancestors 'none'`（或 `X-Frame-Options: DENY`）、`Referrer-Policy`、HSTS 即可。

### 2.8 审计确认做得好的地方（保持不变）

- **SQL 注入面为零**：全部 `sqlx` `?` 参数绑定；history 用 4 个固定 SQL 分支（`lib.rs:666+`）而非拼接 SQL；`EXPLAIN QUERY PLAN` 有测试锁定不出现 `SCAN c`（`tests/history.rs:415-440`）。
- **隐私字段控制**：`claim_json` / `history_item_json` 手工挑字段，不外泄 `source_ip`（有测试断言 `tests/sender.rs:155`、`tests/history.rs:363`），也不直接序列化 `ClaimRow`（避免 `lock_*` 等内部列外泄——后续维护请保持这个习惯，别图省事改成 `Json(row)`）。
- **日志注入防护**：`sanitize_log_field` 转义控制字符并限长，有专门单测验证换行/ANSI 伪造日志被拦截（`routes.rs` tests）。
- **CSRF / 跨域 / XSS 基础面**：无 Cookie/会话（无环境权限可借）；`Json` 强制 `application/json`（实测 `text/plain` 415）；未启用 CORS（实测 `OPTIONS` 405、无 `Access-Control-Allow-Origin` 头），浏览器跨域 JSON 提交和读取都会被预检拦截。
- **并发正确性与资金安全**：
  - `WriteTx`（`lib.rs:366-414`）专门用 `pool.acquire()` + `close_on_drop` 解决了 sqlx 0.8 `BEGIN IMMEDIATE` 在 `lock_handle` 窗口被取消时把脏事务连接还回连接池的问题——这是很到位的细节。
  - 发送器先落库签名交易字节与哈希、再广播；重播只发原字节且有递增退避与 50 次上限；`classify_rejection` 在标记失败前二次按哈希核查防把已上链交易误判失败；`input_occupancies` 主键 + `UPDATE claims ... WHERE status='queued'` 原子领取行数校验保证并发组批不重复占用输入。
  - 模式门禁（`claim_sender_mode` + `meta.sender_mode`）防 mock 库与真实库混用；创世哈希 + chain name 双重门禁防误连主网/假节点；密钥强制 0600、私钥不进 env/日志、双热钱包 lock 分离。

---

## 3. 并发抗压实测与容量评估

### 3.1 测量条件与可外推边界

- **代码与构建**：当前工作区 `cargo build --release --locked --offline --features local-mock --bin faucet`。
- **为什么本地 mock 模式的 HTTP/SQLite 数字对生产有参考意义**：核对代码可确认，`/healthz`、`/api/config`、`/api/claims/{id}`、`/api/claims/history`、`POST /api/claims` 这 5 个 handler 在 `Mock` 与 `PudgeReal` 下执行的是**完全相同的函数、参数校验、SQL、事务与连接池代码，且都不调用任何 RPC**。唯一差异是 `/api/config` 返回的 mode/network 字符串以及后台发送器用的引擎/节点适配器（后台不占用 HTTP handler 路径）。
- **硬件与环境差异（外推时要打的折扣）**：
  - 本机为 macOS arm64（8 核）、本地 NVMe/APFS；服务端 Linux 容器卷 / 云盘的 `synchronous=FULL` fsync 延迟若更高，**写 TPS 平台期会按 fsync 延迟成反比下降**（例如单次 commit fsync 需 5ms，单写者理论上限就约 200 提交/s）。
  - 压测客户端是单机 Python 3.9 `http.client` keep-alive 线程池：小 JSON 接口在 **~10,000 RPS** 左右撞到 Python GIL 上限（`/healthz` 与 `/api/config` 在不同并发下都停在 ~10.1k–11.0k RPS 就是这个原因），因此这两个接口的数字是**客户端测量下限而非服务端上限**；`history` / `{id}` 的 RPS 同样偏保守。
  - 多源 IP 通过回环上 `FAUCET_TRUSTED_PROXY_HOPS=1` + 合成 `X-Forwarded-For` 模拟（请求本身从 `127.0.0.1` 发出）。真实公网 RTT（几十毫秒）会比回环排队更宽松，但 ingress 代理转发会增加额外跳数延迟。
  - 仓库既有报告 `docs/pudge-concurrency-throughput-benchmark.md` 的 481–746 RPS 是另一套客户端条件（非 keep-alive 短连接、单源 IP 很快撞 429），与本次 keep-alive 全成功写入数字口径不同，不可直接横向比大小。
- **未测范围**：未对真实 Pudge 节点或线上服务打任何负载；未测 1,000+ 并发持续数十分钟的稳态（含 WAL checkpoint 长期行为、Linux 容器卷 fsync 曲线、公网 RTT 分布）；未在开启 `FAUCET_TRUSTED_PROXY_HOPS=1` 的真实多层代理链下测 XFF 边界（仅代码审查 + 既有单测）。

### 3.2 只读 API 实测结果

条件：预置 10,000 条 `claims`（70% confirmed / 20% queued / 10% broadcast 混合资产），`RUST_LOG=faucet=info`（保留完整 INFO 访问日志写入），`--no-sender`，每格持续 3s：

| 接口 | 并发 20 RPS（p50 / p95 ms） | 并发 100 RPS（p50 / p95 ms） | 状态码 | 评估 |
| --- | --- | --- | --- | --- |
| `GET /healthz` | 11,010（1.6 / 3.8） | 10,211（7.7 / 21.6） | 100% 200 | 纯内存、零 DB，客户端 GIL 封顶。非常抗压。 |
| `GET /api/config` | 10,716（1.7 / 3.9） | 10,049（7.7 / 22.3） | 100% 200 | 纯内存拼装 JSON，客户端 GIL 封顶。注意每请求 1 行 INFO 日志。 |
| `GET /api/claims/{id}` | 9,434（1.8 / 4.8） | 8,228（9.7 / 27.7） | 100% 200 | 1–2 次主键查询，很轻。 |
| `GET /api/claims/history`（默认 limit=20） | 3,968（4.6 / 7.7） | 4,063（24.4 / 27.7） | 100% 200 | keyset 索引扫描，成本恒定（`limit` 上限 50），不随翻页深度退化。 |
| `GET /api/claims/history?limit=50&asset=ckb` | 1,541（11.9 / 21.4） | 1,593（62.3 / 71.3） | 100% 200 | 每页返回体最大（50 行），仍约 1.5k RPS，无 5xx。 |

后台发送器同时活跃写库（mock sender 每 200ms 一轮，实际组批/更新状态）时：
- `GET /api/claims/history`（50 并发）：**3,743 RPS，p50 13.0ms / p95 16.5ms，100% 200**。
- `POST /api/claims`（100 并发正常多源提交）：**2,865 RPS，p95 33.5ms，100% 200**。
→ WAL 读写并行成立，发送器的短写事务不会把读接口卡住。

**前端正常轮询换算**（核对 `app.js`）：
- 活跃申请轮询 `POLL_MS = 1500`（`app.js:12`），且只轮询当前活跃单，终态（`confirmed` / `failed` / `rejected`）即停止（`app.js:1668`）。
- 全局历史首页每 `HISTORY_REFRESH_MS = 20000` ms 刷新一次，仅 `document.visibilityState === "visible"` 时执行（`app.js:15,2123-2127`）。
- 页面加载时 `syncRecentClaimsStatus` 对本地非终态记录一次性补查，数量受 `recentItemsFromStorage` 默认 `limit = 5` 与 `MAX_TRACKED_APPS = 8` 约束（`app.js:1432,20`），之后记入 `recentSyncAttempted` 不重复打。

按此折算：
- **1,000 个同时有未结申请且页面可见的用户**：约 **667 RPS `{id}` + 50 RPS `history`**，对比本地实测 ~8,200 RPS 与 ~4,000 RPS，余量约 **6–12 倍**。
- **10,000 个同时有未结申请的极端活动场景**：约 **6,670 RPS `{id}` + 500 RPS `history`**，逼近单实例（10 连接池 + INFO 日志）的 `{id}` 吞吐边缘。届时最有效的微调不是加 DB 连接，而是：把 `POLL_MS` 从 1.5s 调到 3s、给 `{id}` 响应加 1s 进程内缓存、把轮询日志降为 `debug`。
- 爬虫/恶意刷只读接口时，单次成本最高的是 `limit=50` 的 `history`（~1,500 RPS 本地量级）。正常限流（如单 IP 30 r/s）下完全够用；若发现有人集中刷 `history` 首页，加一个按 `asset` 键的 2–5s 进程内缓存就能挡掉绝大部分重复查询（目前不必提前做）。

### 3.3 写入 API（`POST /api/claims`）实测结果

条件：每请求独立源 IP（XFF 模拟）+ 独立新地址 + 唯一 `request_id`，全部在默认额度内（不因 429 提前退出），`--no-sender`，`RUST_LOG=faucet=info`：

| 并发（客户端线程数） | 请求数 | RPS | p50 ms | p95 ms | p99 ms | max ms | 状态分布 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 25 | 500 | 1,912 | 4.8 | 12.7 | 148.9 | 259.7 | 200 × 500（0 错误） |
| 100 | 2,000 | 2,940 | 26.1 | 28.1 | 87.0 | 577.4 | 200 × 2,000（0 错误） |
| 200 | 4,000 | 2,937 | 54.3 | 59.0 | 85.5 | 1,131.1 | 200 × 4,000（0 错误） |
| 500 | 10,000 | 3,114 | 141.9 | 169.7 | 216.8 | 2,155.2 | 200 × 10,000（0 错误） |

解读：
- 本机快盘上 `BEGIN IMMEDIATE` + `synchronous=FULL` 串行提交平台约 **2,900–3,100 提交/s**。并发超过 ~100 后总吞吐不再增加，而是排队时间线性增长（符合 Little's Law）。由于连接池只有 10 个连接，多出的并发请求在池前排队（`acquire_timeout=30s`），拿到连接的 10 个在 SQLite 写锁排队（`busy_timeout=5s`）。
- 在慢磁盘或更高到达率下，当排队超过 5s 就会开始出现 `SQLITE_BUSY`（HTTP 500），而不是无限慢慢等。因为排队中的请求客户端会取消/断开，`WriteTx` 的 `close_on_drop` 能把事务回滚干净、不污染连接池，这点在突发取消下是安全的。
- **结论**：对测试网正常活动（几十到几百并发同时点领取，或短时每秒几十~几百笔提交）**绰绰有余**。扛不住的是**没有任何外层限流时的持续超额多源洪峰**（表现为尾延迟上升直至 5s/30s 超时 500），以及洪峰顺带产生的日志写入。

### 3.4 端到端发币吞吐（写入 API 的最终兑现能力）

接单 RPS（每秒几千）和链上发放 RPS 是两个完全不同的指标：
- 每批上限 `FAUCET_SENDER_MAX_RECIPIENTS`（默认 100），实模式默认 10s 轮询一次；组批在写事务外做 RPC 选币/签名（架构 §4 的正确取舍），持久化后才广播，网络确认期间 HTTP 照常接单。
- 既有真实链上小样本（`docs/pudge-concurrency-throughput-benchmark.md` §4.2/§4.3）实测：
  - 公开 RPC 普通读 p50 ~1.1–2.2s，`estimate_cycles` p50 ~3.3s，`get_live_cell` p50 ~1.3s。
  - 3 批广播→1 区块 `committed`（DB 里就记为 `confirmed`，不是 ≥4 确认）耗时 **24–52s**；而找零 cell 要达到 `--pudge-confirmations 4`（≥4 区块 + 索引器 tip 追平）才能再次花出，单 cell 钱包第 2 批曾因此等了 **~205s**。
  - 用回环 stub 代替公网 RPC 时，85 笔申请 0.2–0.32s 就能全部组批广播 → 证明**发送慢的主因是公网 RPC 延迟/吞吐与链上确认/输入解锁窗口，不是代码组批逻辑本身**。
- 因此若不做输入预拆、又把轮询和 RPC 压得很紧，队列会越积越长；同时 2.4 节的无超时 RPC 一旦挂住就会让队列永远不动。对外看这就会表现为"API 写入都返回 200，但发币卡死"。

---

## 4. 建议行动清单（按投入产出排序）

### A 档：零业务代码改动（只改 Compose / ingress / 配置，建议优先落地）

1. **给 Compose 加日志轮转**（直接封死 §2.1 磁盘打满风险）：
   ```yaml
   # faucet/compose.yaml services.faucet
   logging:
     driver: json-file
     options:
       max-size: "50m"
       max-file: "3"
   ```
   宿主机若用 systemd / 其他日志驱动也确认有容量上限。
2. **核对 `FAUCET_TRUSTED_PROXY_HOPS` 并强制单一流量入口**：
   - 直连（无反代）→ 保持 `0`。
   - 前面有 1 层 nginx/ALB → 设为 `1`（Cloudflare→ALB→容器为 `2`），并确保**所有请求都经过这固定层数的代理**；防火墙/安全组/端口映射只放 loopback 或内网代理来源，杜绝绕过代理直连后伪造 XFF。
3. **`FAUCET_STATS_ENABLED` 公网保持 `false`**；如监控需要开启，在**所有公网入口**（包括 ALB 直连地址）拒绝 `/api/stats`，监控通过内网 Service / 本机 / SSH 隧道抓取。
4. **在 TLS ingress 加基础限流、超时与安全响应头**（示例值按实际活动人数调整）：
   - `POST /api/claims`：按真实客户端 IP 限流，例如 nginx `limit_req_zone` `rate=10r/s`、`limit_req burst=20 nodelay`，`limit_req_status 429;`（正常用户几秒点一次足够，脚本爆破直接被挡在容器外，既不碰 SQLite 也不写应用 WARN 日志）。
   - `/api/` 整体兜底限流（如 `30r/s, burst=60`）+ 连接数限制（`limit_conn`），防爬虫把只读接口刷满。
   - 超时防慢连接：`client_header_timeout 10s; client_body_timeout 10s;`（反代自身的 `proxy_read_timeout` 保持合理值即可）。
   - 响应头：`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`（或 CSP `frame-ancestors 'none'`）、`Referrer-Policy: strict-origin-when-cross-origin`、HTTPS 下 `Strict-Transport-Security`。
5. **热钱包备货与参数**：按 `docs/faucet-ops-cli.md` 预拆适量独立已确认输入（经验甜点位 4–10 枚适中面额 cell，避免上百碎 cell 放大 `get_live_cell`）；共享公开 RPC 保持默认 10s 轮询。

### B 档：小代码改动（不改表结构、不改架构，建议近期挑做）

按性价比从高到低：

1. **日志降噪（配合 A1 根治磁盘风险）**：
   - 把 `/api/claims/{id}` 与 `/api/claims/history` 纳入 `is_low_noise_path`（`debug!` 记录，默认 `faucet=info` 下不输出）。
   - `/api/claims` 的 4xx 不要 handler 和 `log_http_request` 双打 `warn!`：建议保留中间件一处访问日志（401/403/404/429 降为 `info!` 或采样 `warn!`），handler 内的校验失败/配额拒绝改 `info!`/`debug!`。404 路径探测（`/wp-admin` 之类）也可降为 `info!`/`debug!` 避免扫描噪声顶满 WARN。
   - 注意同步更新 `routes.rs` 里断言日志级别与字段的现有单测。
2. **动态 GET API 加 `Cache-Control: no-store`**（`/api/config` 可选 `no-cache`），防止任何中间缓存把状态查询缓存住；`error_response` 中 `SubmitError::Internal` 的 `detail` 固定为通用文案，`InvalidRequestId` 的 `detail` 截断长度。
3. **发送器 RPC 超时、连接复用与错误隔离**：
   - 用 `CkbRpcClient::new_with_timeout(uri, Duration::from_secs(15..30))` 替代 `new`，并让 `PudgeNode` / 引擎持有并复用 `CkbRpcClient`（`Clone` 共享 `reqwest::Client` 连接池），消除每次 RPC 重新建 client + TLS 握手的开销（也能直接降低公网 RPC p50 延迟与 ephemeral 端口占用）。
   - `Sender::run` 对 `self.tick()` 包一层 `tokio::time::timeout`（例如 2–3 个轮询周期上限）作为最后兜底；`reconcile` 对多批次状态查询用有限并发（如 `buffer_unordered(5)`）代替逐个串行 await（结果仍按原状态机顺序安全落库）。
   - `tick` 内各资产 `build_batch` 错误改为各自记录日志继续下一资产（去掉跨资产 `?` 短路），避免 CKB 构造报错挡住 cWBTC。
4. **缩短重启断流 + 优雅停机**：
   - 缓存或钉死经创世哈希校验后的 sighash `cell_dep`（不再每次下载 2.3MB 创世块），或调整 `main.rs` 顺序：先 bind 端口并提供 `/healthz`、静态页、只读接口，引擎未就绪前 `POST /api/claims` 返回 `503 asset_unavailable`/`service_unavailable`。
   - `axum::serve` 接 `.with_graceful_shutdown(...)`（监听 `SIGINT`/`SIGTERM`），停机时先停止接新连接、让在途短请求收尾。
5. **可选字段与计额收紧**：
   - `GET /api/claims/{id}` 响应去掉前端未使用的 `request_id`（同步改 `tests/intake.rs:310,601` 断言与 `faucet/README.md` 接口表）；`rejection_reason` 如要收敛需同步改 `app.js` 展示逻辑，不急着动。
   - IPv6 计额 IP 归一到 `/64`（例如把 `Ipv6Addr` 前 64 位作为计额 key 字符串存入 `source_ip` 或另算计额列——注意改 `source_ip` 存储口径会影响历史 IP 查询与审计含义，建议只在做新一轮迁移/文档说明时做，或单独加 `ip_prefix` 列；测试网小规模下**也可以只靠 ingress 对 IPv6 按 /64 限流**，零代码更划算）。
   - `occupied_outpoints` SQL 加 `JOIN batches b ON b.id = io.batch_id WHERE b.status != 'confirmed'`（只统计未确认批次占用；`rejected` 批次 `status` 仍为 `batched`/`broadcast` 因此仍保留占用，**绝不自动释放终态拒绝批次的占用**，符合 README §7 安全约束）。注意改完跑 `concurrency` / `sender` 测试验证双发送器不重复选输入。

### C 档：中期可选（当前规模和威胁下不必急着做）

- 应用内 `tower-http` `ConcurrencyLimitLayer` / `TimeoutLayer` 或令牌桶限流：若 ingress 限流已覆盖且端口不直连公网，应用内可不加（少一层状态）；只有当服务可能在无防护端口直接暴露时才需要应用内兜底。
- `/api/claims/history` 首页 2–5s 进程内缓存：本地已无缓存跑到 ~4,000 RPS，等真观察到爬虫集中刷首页再加。
- `{id}` 状态查询 1s 缓存 / 前端 `POLL_MS` 放宽到 3s：仅在同时在线未结申请用户接近万级时才需要。

---

## 5. 本次执行的验证与产物

| 验证项 | 结果 |
| --- | --- |
| `git fetch origin && git rebase origin/main` | 成功，基线 `c7a07cf` |
| `cargo test --locked --offline --manifest-path faucet/Cargo.toml`（默认生产 feature） | 全部通过（0 失败） |
| `cargo test --locked --offline --features local-mock --manifest-path faucet/Cargo.toml` | 全部通过（0 失败） |
| 本地回环并发/洪峰压测脚本 `faucet/scripts/api_security_bench.py` | 跑通，结果落盘 `evidence/task-6a3f7029a8-api-audit-bench.json`；全程只访问 `127.0.0.1`，跑完临时目录与进程已清理 |
| 业务代码是否改动 | **未改动**（本次只交付审计报告、可复跑压测脚本与压测证据 JSON） |

复跑本地压测（需先构建 local-mock release 二进制，纯回环、不触网）：

```sh
cargo build --release --locked --offline --features local-mock --manifest-path faucet/Cargo.toml --bin faucet
python3 faucet/scripts/api_security_bench.py --out /tmp/api-audit-bench-rerun.json
```

**审计未覆盖 / 未验证的边界**：
- 未访问线上服务器、容器运行参数、实际 ingress（nginx/ALB/Cloudflare）配置与防火墙规则，因此线上实际的 `FAUCET_TRUSTED_PROXY_HOPS`、日志驱动与轮转、是否绕过代理直连后端、TLS/HSTS 头配置均**未核实**——上面 A 档多项依赖线上核对。
- 未做真实公网 RPC / 线上 faucet 的负载测试，未测 Linux 生产磁盘 fsync 下的写锁饱和点、未测 >500 并发持续洪峰下 5s `SQLITE_BUSY` 与 30s pool 超时 500 的实际触发阈值。
- 未审查 `faucet-ops` 拆分/回收交易在真实链上的资金逻辑（超出本次 HTTP API 范围），也未做完整第三方依赖 CVE 扫描（`cargo audit` 未运行）。
