# CKB 测试网水龙头重构方案

面向接手实现和运维的工程师。范围对应 DevRel 事项 #8，合并 CKB 与 cWBTC 水龙头并替换旧服务。业务目标是保留现有开发者入口，让活动高峰时的申请能快速排队和成批发放，并在发送器崩溃或节点响应不明确时安全恢复。

## 1. 方案与范围

- 一个 Rust 应用提供同源网页、HTTP API 和后台发送器。建议 Axum、Tokio、SQLx、SQLite 与官方 `ckb-sdk`，以容器部署在一台主机。可以沿用现有页面或将表单收敛为静态资源。浏览器负责交互，后端负责验证与签名。
- 主站是 `faucet.nervos.org`。CKB 和 cWBTC 分别有独立的热钱包、额度策略、输入库存和批次。使用 Pudge 上现有 cWBTC 资产及独立热钱包，发行方密钥保持离线。
- **CKB 和 cWBTC 首版都要支持多收款输出交易。** 一批领币对应一笔链上交易。不同批次有独立输入时，单个发送进程也能让多笔同时在途。
- SQLite 是长期默认选型。部署假设是服务可以在单机运行，整机故障后允许暂停发币并按预案恢复。若团队确定需要跨主机持续可用，再按实际服务目标选择具备共享存储和故障切换的部署方式。

## 2. 现有实现与调研证据

| 仓库与复核版本 | 可复用的行为 | 重构要解决的问题 |
| --- | --- | --- |
| [CKB 前端 `367ca48`](https://github.com/nervosnetwork/ckb-testnet-faucet-frontend/tree/367ca483306c9aa91a6dd3d3336840b850d2d8e5) | React/Vite，地址、金额、剩余额度、余额、领取历史和 Explorer 链接 | 把固定 CKB 的页面改成双资产入口，同时保留旧页面及调用方依赖的行为。 |
| [CKB 后端 `abd5f33`](https://github.com/nervosnetwork/ckb-testnet-faucet-backend/tree/abd5f33afc28c42c584126897672dc11920dc52e) | Rails、PostgreSQL、Redis、自定义 Ruby SDK 和独立发送进程。一次从最多 100 条待处理记录中按哈希分组，将未分配交易的申请按地址合并到一笔多输出交易 | 广播后才存哈希，存在崩溃窗口。查不到旧交易时可重新构造，存在重复付款风险。全局缓存键节流发送。 [发币源码](https://github.com/nervosnetwork/ckb-testnet-faucet-backend/blob/abd5f33afc28c42c584126897672dc11920dc52e/app/services/send_capacity_service.rb) |
| [cWBTC `11ea764`](https://github.com/RetricSu/cwbtc-faucet/tree/11ea764ef7a455adf87ad00c219726bd67fc614e) | Express、SQLite、CCC 和静态指南。一次发 100 cWBTC，单个接收 cell 预留 200 CKB，发送器通常等确认后再领下一条 | 模拟 RPC 验证了确认超时会标为失败并停止追踪，重启会略过留在 `processing` 的申请。需要多收款输出和可恢复发送状态。 [发送器源码](https://github.com/RetricSu/cwbtc-faucet/blob/11ea764ef7a455adf87ad00c219726bd67fc614e/src/worker.ts) |

旧 CKB 前端生产构建通过。cWBTC 类型检查、构建、两项现有单测和本地 HTTP 冒烟通过。旧 Rails 的 36 个 Ruby 文件通过语法检查，锁定 SDK fork 可访问，完整测试受本地原生依赖编译阻塞。上述结论覆盖复核版本及执行过的检查。Rust 批量转账和部署切流属于后续实施验收。

2026 年 12 月 9 日只读观察中，CKB 首页和生产历史 API 返回 `200`，历史接口的最近 15 条记录标记为已上链。cWBTC 余额接口当时按代币估算约可发 99,966 笔，按 CKB 容量估算约可发 66 笔。这是库存快照，切流前要重新读链和核对钱包。 [CKB 历史 API](https://faucet-api.nervos.org/claim_events) · [cWBTC 余额 API](https://faucet-cwbtc.ckb.dev/api/balance)

### 其他水龙头的做法

| 参考实现 | 对本项目有用的做法 |
| --- | --- |
| Bitcoin Signet Coinbin | SQLite 队列支持多输出批量付款，签名交易先持久化再广播。广播结果不明确时保留原交易，避免另起一笔。项目要求同一钱包只有一个写入实例。 [项目文档](https://github.com/lnliz/faucet.coinbin.org#quick-run-with-docker) · [处理器](https://github.com/lnliz/faucet.coinbin.org/blob/main/service/processor.go#L230) |
| Cardano IOG Faucet | 运营先补充固定面额 UTxO，申请时原子选走一枚。提交器拿到节点提交结果后就处理下一笔，链上确认可以同时进行。 [补仓指南](https://github.com/input-output-hk/cardano-playground/blob/main/docs/explain/faucet-setup.md#filling-the-faucet) · [领取实现](https://github.com/input-output-hk/cardano-faucet/blob/master/cardano-faucet/src/Cardano/Faucet/Web.hs#L715-L763) · [提交器](https://github.com/input-output-hk/cardano-faucet/blob/master/cardano-faucet/src/Cardano/Faucet.hs#L468-L493) |
| Litecoin / BTC Testnet4 CypherFaucet 与 Dogecoin Shibe Technology | SQLite 可以承担领取记录。CypherFaucet 在短事务里占领取名额，提交后调用节点钱包。两者均有通过 `sendtoaddress` 单笔付款的实现。 [CypherFaucet](https://github.com/Tech1k/cypherfaucet.com/blob/master/core-faucet.php) · [Dogecoin 水龙头](https://github.com/ShibeTechnology/dogecoin-testnet-faucet/blob/HEAD/backend/rpc/rpc.go#L198) |
| Ethereum PoWFaucet | 普通付款按账户 nonce 管理多笔在途交易。可选 EIP-7702 批量模式在其实现中保留一笔批量交易在途，用单批人数提高吞吐。示例默认用 SQLite。 [配置](https://github.com/pk910/PoWFaucet/blob/master/faucet-config.example.yaml) · [调度代码](https://github.com/pk910/PoWFaucet/blob/master/src/eth/EthClaimManager.ts#L348-L384) |

## 3. 产品与兼容性

在同一页用两个资产 Tab。默认 CKB，`?asset=cwbtc` 直达 cWBTC，供旧入口和 Fiber 文档深链。共用地址输入、请求状态、交易链接。切换资产保留输入地址，重新按目标资产验证。显示等待组批、已广播、已上链或可说明的失败状态。余额、额度、历史按资产查询，余额查询可以用带更新时间的缓存，避免访客刷新直接放大节点请求。

| 行为 | CKB | cWBTC |
| --- | --- | --- |
| 单次金额 | 10,000 / 100,000 / 300,000 CKB | 100 cWBTC，8 位小数 |
| 限额 | 地址自然月 300,000 CKB，IP 滚动 24 小时 600,000 CKB | 仓库默认地址冷却 10 分钟、IP 冷却 60 秒，滚动 24 小时按地址 3 笔、IP 30 笔、全局 200 笔 |
| 收款地址 | 兼容当前支持的 Pudge 地址，迁移前用旧地址样例校验允许范围 | 首版沿用 Pudge 标准 secp256k1 地址 |
| 用户信息 | 热钱包余额、历史、剩余额度、Explorer 链接 | 领取状态、可发笔数或领取可用性、Fiber 指南、Explorer 链接 |

服务端解析地址并基于规范化后的 lock script 判断同一收款人，避免两种地址编码各占一份额度。旧政策中的自然月以原 Rails 的北京时间语义复核，窗口定义和失败是否返还额度应写成显式规则。沿用已接单即占额度的原则时，自动释放只适用于确定未广播的失败。现有 cWBTC 指南和身份配置继续可访问。 [CKB 规则](https://github.com/nervosnetwork/ckb-testnet-faucet-backend/blob/abd5f33afc28c42c584126897672dc11920dc52e/app/services/claim_service.rb) · [cWBTC 配置](https://github.com/RetricSu/cwbtc-faucet/blob/11ea764ef7a455adf87ad00c219726bd67fc614e/.env.example)

旧版 offckb 使用 `faucet-api.nervos.org/claim_events` 提交领取。新版服务保留 `POST /claim_events` 作为升级提示入口，返回 `410 Gone` 和 JSON 错误，不受理申请。切流时应确认旧域名的对应请求能到达该路由。cWBTC 老域名前端可跳转到新 Tab，正在轮询的旧领取 ID 以及被调用的 API 需按兼容窗口继续工作。全量历史导入和永久旧 API 兼容单独划范围。

## 4. 为什么选 SQLite

**要串行的是很短的状态更新和同一个输入的占用。链上等待可以并行。** 有两百人提交申请时，可以用独立的短写事务完成两百次入队。发送器可把一批申请组合成一笔交易，网络确认期间应用继续收下一批。SQLite 的 WAL 支持读写并行，同一时刻只有一个写事务。关键是让这个写事务只做本地校验、写记录和占用输入，RPC、签名、构造交易和等确认在事务外执行。 [SQLite WAL](https://sqlite.org/wal.html#concurrency) · [CKB Cell 模型](https://docs.nervos.org/docs/ckb-fundamentals/cell-model)

| 维度 | SQLite | PostgreSQL |
| --- | --- | --- |
| 接单与额度 | 单机 WAL，读写可并行，写事务依次提交流程。通过短事务、索引、超时和实际压测管理竞争 | 行级锁和并发写入，在多写者相互独立时更有余量 |
| 发币吞吐 | 一台机器可同时跟踪多批交易，实际取决于每批人数、可分配的输入和节点确认 | 能跨机器共享队列与占用记录，仍需协调同一钱包的输入 |
| 部署与维护 | 本地持久卷，一个应用及其数据库文件。需要在线备份、异机保留和恢复演练 | 可用托管备份、按时间点恢复和故障切换。收益取决于服务配置，额外引入独立数据库和网络依赖 |
| 主机故障 | 停发、从备份恢复，再核对已上链与在途交易 | 应用主机可以换机连接同一个库。数据库故障时能否快速接管取决于副本和运维机制 |

SQLite 的落地边界是本地持久卷、一个钱包写入进程、`WAL`、`synchronous=FULL`、有界的 `busy_timeout` 和异机在线备份。发币关键提交只有在本地数据库确认持久化后才能进入广播。定期演练从备份恢复并复核钱包。衡量选型的指标是入队延迟、SQLite 锁等待／`SQLITE_BUSY`、队列最老等待时间、已广播待确认时长。先用模拟 RPC 压测。反复出现由写锁导致的超标，或明确采用跨主机自动接管时，再评估 PostgreSQL。 [SQLite 在线备份](https://www.sqlite.org/backup.html) · [PostgreSQL 连续归档与时间点恢复](https://www.postgresql.org/docs/current/continuous-archiving.html)

## 5. 批量发放与输入库存

1. **组批。** 分资产按最早入队优先取一批合格申请。满员立即发，首条等到配置时限也发。以配置值控制最多收款人、最长等待时间和在途批次数。队列只对短数据库操作持锁。配置待 Pudge 验证后定，旧代码每轮取 100 条仅作为历史参考。
2. **构造。** CKB 将收款金额映射为多输出。cWBTC 为每个收款人创建使用同一资产 type script 的独立输出，按批总额选 cWBTC 输入，处理可选代币找零输出、普通 CKB 输入、容量找零及费用。代币以 8 位小数显示，在应用里用受检 `u128` 和 16 字节小端编码，API 和数据库保存精确整数表示。地址范围、金额、输出容量和脚本依赖在签发前校验。
3. **确认资产和 SDK。** 固定现有 Pudge cWBTC 的 `code_hash`、`hash_type`、完整 `args` 与 cell dep，以现有 `src/config.ts` 和 Fiber 的类型配置为参照。Rust SDK 的 CKB 容量构造器可以复用。通用 UDT builder 可传完整 type script，但复核版本只选中第一个发送方 UDT cell。先用它验证多收款。如果补仓后需要合并多个小额 cWBTC 输入，补上多输入选币并测试金额守恒、依赖和找零。 [现有 cWBTC 参数](https://github.com/RetricSu/cwbtc-faucet/blob/11ea764ef7a455adf87ad00c219726bd67fc614e/src/config.ts#L97-L112) · [Fiber cWBTC 示例](https://www.fiber.world/docs/build/cwbtc-payment) · [Rust SDK UDT builder](https://github.com/nervosnetwork/ckb-sdk-rust/blob/1fbf3d4c9b35ef90bdb9e6621a8d26edde6325ce/src/tx_builder/udt/mod.rs#L270) · [xUDT 规范](https://github.com/nervosnetwork/rfcs/blob/master/rfcs/0052-extensible-udt/0052-extensible-udt.md)
4. **管住可用输入。** 用 `outpoint = (tx_hash, output_index)` 唯一标识并占用本笔交易的每个输入，包括补容量和付费的普通 CKB cell。下一批跳过已占用输入。库存允许时让不同批次同时在途。需要补仓时在同一热钱包内拆出独立输入。正式启用多批在途前验证索引延迟、余额不足和输入冲突。
5. **按容量备货。** 沿用现有 200 CKB 接收输出配置时，20 笔需 4,000 CKB，200 笔需 40,000 CKB，另计费用和找零所需容量。批量减少交易笔数及等待找零的次数。每个接收输出仍要占用容量。告警应同时看代币库存、可用 CKB 容量和可分配输入数量。 [CKB 容量说明](https://docs.nervos.org/docs/assets-token-standards/economics)

## 6. 数据、状态与恢复

用三类持久记录表达业务。申请记录保存资产、规范化地址、金额、额度时间、状态和所属批次。批次记录保存签名交易、哈希、广播尝试与链上状态。一批共享一个哈希，每条申请独立查询。输入占用记录以 outpoint 做唯一约束。领取端的可重试请求用请求标识与参数绑定，防止同一 HTTP 提交重复入队。

| 时点 | 持久状态和处理 |
| --- | --- |
| 接单 | 同一短事务内查额度并创建申请。返回领取 ID，前端开始查状态。 |
| 构造中 | 原子领取一组任务，标记由该批处理。选币和签名在事务外，签发前仍要对全部输入做唯一占用。占用冲突时重新选币。 |
| 待广播 | 同一事务持久化签名后的完整交易、哈希、输入占用和批次成员。仅广播已持久记录的字节。 |
| 广播与确认 | 节点接收后按哈希轮询。RPC 超时或节点暂时查不到交易时继续对账，允许受控重播同一份签名交易。链上状态达到配置的确认门槛后更新整批申请。 |
| 重启与异常 | 只回收有充分依据尚未进入广播的构造中申请。有持久化签名交易的批次按原哈希恢复。确认交易已失效或输入冲突时，按链上与钱包证据处置，保留人工核对入口。 |

把 RPC 明确拒绝、暂时失败、查不到、已广播、已上链和达到确认门槛分开处理。RPC 超时不能判定发币失败。从旧备份恢复时，先暂停发送，核对恢复点以后的申请、钱包交易、可用输入和在途批次，再决定重播、补记或继续保持暂停。 [CKB 交易状态说明](https://docs.nervos.org/docs/how-tos/how-to-query-tx-state) · [Coinbin 广播恢复实现](https://github.com/lnliz/faucet.coinbin.org/blob/main/service/processor.go#L276)

## 7. 交付与切流

| 阶段 | 产物与验收 |
| --- | --- |
| 1. 链上技术验证 | 用专用测试钱包验证普通 CKB 批量和实际 cWBTC 多收款交易。核对 recipient outputs、代币总量、费用与容量找零，测量签名交易体积、脚本 cycles 和确认时间。验证两批互不重叠的输入可以分别广播。 |
| 2. 服务与页面 | 同源双 Tab、批量队列、领取状态、额度规则、数据库迁移、受保护的运维查询、容器和本地演示。用模拟 RPC 做并发入队测试，确认额度不重复扣、同一输入不重复占用、两种资产可独立处理。 |
| 3. 故障与运行验证 | 覆盖构造期间崩溃、落库后未发、节点已收但响应超时、重启、输入冲突、索引延迟、容量不足和备份恢复。验证恢复沿用原始交易字节和哈希。监控最老队列年龄、入队延迟、广播到确认时长、在途笔数、可用输入和库存。健康检查区分进程在线与可发币。 |
| 4. 迁移和切流 | 盘点旧 API 调用方、数据导出和域名路由，确认专用热钱包已补仓。暂停旧发送器并核对未结交易和额度窗口，备份现有 PostgreSQL、SQLite 及迁移用的状态，再启用新发送器和流量。先演练回滚时如何停发、保留新记录并核对钱包，然后才安排切流。 |

CKB 迁移至少要覆盖当前自然月额度和 IP 滚动 24 小时窗口。cWBTC 迁移至少要覆盖冷却、滚动 24 小时策略和在途 ID。延续 IP 口径时，需要在受限环境内核对旧 cWBTC 的散列盐及 CKB 原始 IP 的转换口径。迁移后的数据对外通过既定用户接口暴露。密钥通过挂载的秘密文件或现有密钥管理方案提供，镜像和仓库只保存示例配置。两把发放私钥的容器挂载、交接、轮换与重启地址核对，以及外部出资钱包直转热钱包的补仓流程（`faucet-ops replenish`，不触碰线上热钱包私钥）见 [`dual-asset-replenishment-runbook.md`](dual-asset-replenishment-runbook.md) 与 [`faucet-ops-cli.md`](faucet-ops-cli.md)。

### AI 执行估算

| 里程碑 | 单个 AI agent 的执行时间 |
| --- | ---: |
| 原先按双资产服务估算的预发布版 | 8–14 小时 |
| cWBTC 首版批量与多输入／在途验证的增量 | 约 2–4 小时 |
| 双资产批量预发布版累计 | 约 10–18 小时 |
| 故障注入、迁移演练、监控、运维和回滚 | 再加约 6–10 小时 |
| 达到可切流状态累计 | **约 16–28 小时** |

这是按实际实现、调试和运行测试的时间修订的估算。依赖 Pudge 上的 Rust 多收款试验、可用的热钱包和有代表性的测试库存。获取生产权限、补资、等待链上确认和安排切流窗口是另计的日历时间。若要完整导入两套历史并长期兼容全部旧 API，上一轮粗估另加 3–6 小时，实施前按实际数据量和调用方重新核算。

接手时先交付 Pudge 批量交易验证，并记录可复查的交易哈希、输出与找零、手续费、批量大小和观察到的确认时间。这个结果决定首版 xUDT builder 的适配范围，以及高峰期批量和库存的初始配置。
