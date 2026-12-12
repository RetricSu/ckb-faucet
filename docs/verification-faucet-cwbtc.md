# 真实 Pudge cWBTC 发送器接入与试发验证

任务 `task_56da5fadf6` 交付。验证日期：2026-12-12。范围仅本地 Pudge 测试网，不含主网、部署、切流、正式补仓或旧 API 迁移。

## 1. 实现范围与开关

- **默认与兼容模式不变**：
  - 默认 `faucet`（mock）：双资产本地模拟发送器，不触真实节点；
  - `--no-sender`：只接单模式；
  - `--real-ckb`（不带 `--real-cwbtc`）：原仅 CKB 真实模式，cWBTC 接单返回 `503 asset_unavailable`，`/api/config` 返回 `assets: ["ckb"]`，页面将 cWBTC Tab 标记为未开放并禁用提交。
- **真实 cWBTC 开放条件**：显式 `--real-ckb --real-cwbtc`，且 `--pudge-cwbtc-secrets` 指向独立 0600 受限 JSON 密钥文件（gitignored `.secrets/`），其推导 lock 必须与 `--pudge-secrets` 的 CKB 热钱包不同，否则拒绝启动。
- **数据库隔离与兼容**：复用 `meta.sender_mode = pudge-ckb-real`，真实库与 mock 库双向拒绝混用；既有仅 CKB 真实库可直接用双资产实模式打开，原 CKB 批次与申请照常查询。实模式启动（含 `--no-sender`）即写入模式标记，先只接单、再对同一专用库开启发送器可直接识别。

## 2. 构造与安全校验（`faucet/src/pudge_cwbtc.rs`）

- 复用 `pudge.rs` 的 Pudge 门禁（`chain=ckb_testnet` + 创世哈希 `0x10639e08…3f9606`，启动与每次广播前校验）、`PudgeNode` 广播/按哈希对账、`Sender` 先持久化签名交易/哈希/成员/输入占用再广播的状态机；`PudgeRealEngine` 按资产分派 CKB（原 `PudgeEngine`）与 cWBTC（新 `PudgeCwbtcEngine`）。
- 使用已验收的 `ckb-sdk =5.1.0` 高层 `SudtTransactionBuilder` + `TransactionSigner`，注入完整 cWBTC type script（`0x25c29dc3…0975bb`、`hash_type=type`、36B args）与 code cell dep（`0xbf6fb538…#0`）。
- 每个收款输出固定 `100 × 10^8` 基础单位（16 字节小端）+ 200 CKB 容量；签前校验收款为标准 Pudge secp256k1 sighash lock 且 200 CKB ≥ 146 CKB 最小占用。
- 代币输入与补容量/付费的普通 CKB 输入均只取专用 cWBTC 热钱包的已确认（默认 ≥4 确认）、不在 `input_occupancies` 中的 live cell，并经节点 `get_live_cell` 复核 lock/type/data/容量；`VerifiedCellCollector` 跟踪已产出 outpoint（含 SDK 内部 clone），防止重复选入。
- 签后独立复核 `validate_cwbtc_tx`：cell deps、逐收款输出 lock/type/容量/金额、代币总量守恒、代币找零（≥146 CKB）、普通 CKB 容量找零（≥61 CKB）、手续费覆盖节点重量费+1000 shannons 余量且不超过 `--pudge-cwbtc-max-fee-ckb`（默认 0.01 CKB）；最终签名交易的全部实际输入与 `BuiltTx.inputs`（即 SQLite 占用记录）一一对应。

## 3. 离线验证

```sh
cargo test --offline --locked --manifest-path faucet/Cargo.toml
# 59 passed: 11 lib + 10 intake + 18 pudge (CKB 回归) + 10 pudge_cwbtc + 10 sender
cd faucet/tests-browser && npm ci && npm run check:mock
# page-check.js (56 断言：51 项基础含 Home/End 键盘回归 + 仅 CKB 实模式 5 项) + async-check.js (32 断言) 全部 PASS
```

`faucet/tests/pudge_cwbtc.rs` 10 项离线测试（不访问外部网络，含本地脚本化 Pudge JSON-RPC）：

1. `token_change_single_input`：单 150 cWBTC 输入支付 100 cWBTC，50 cWBTC 代币找零 @146 CKB + 普通 CKB 找零，签名可恢复专用钱包公钥哈希；
2. `multi_token_inputs_merge_and_exact_cover`：50+80+100 三枚小额代币输入合并支付两笔 100 cWBTC（找零 30 cWBTC），以及 100+100 精确覆盖（0 cWBTC 找零）；
3. `insufficient_ckb_capacity_and_tokens_stay_queued`：代币够但 CKB 容量不足（含 1,000 cWBTC @200 CKB 单输入）或代币不足时返回 `Ok(None)`，申请保持 `queued`；
4. `recipient_fee_cap_and_tamper_checks`：手续费超上限拒绝、非标准 lock/金额/资产拒绝、篡改收款金额/缺失 cell dep/非白名单输入拒绝；
5. `dual_engine_wallet_isolation_and_occupied_skip`：同密钥文件作 CKB+cWBTC 钱包拒绝启动；已占用代币与 CKB outpoint 跳过，最终输入精确等于未占用的专用钱包 cell；
6. `cwbtc_prefix_selection_and_duplicate_recipient_outputs`：可负担前缀选批（3 笔排队、200 cWBTC 库存只组 2 笔）与同收款人输出严格 1-to-1 校验；
7. `dual_engine_independent_cwbtc_fee_cap`：CKB 与 cWBTC 独立手续费上限分别生效；
8. `dual_real_intake_config_and_existing_ckb_query`：双资产实模式接单、`/api/config` 资产列表、既有已确认 CKB 申请查询与 mock 混库拒绝；
9. `restart_after_send_timeout_replays_persisted_cwbtc_tx`（architecture §6–§7）：真实 `PudgeRealEngine` / `PudgeCwbtcEngine` + `PudgeNode` 接本地 loopback stub RPC，2 笔 100 cWBTC 组批（2 枚代币输入 + 1 枚普通 CKB 输入）签名落库后首次 `send_transaction` 返回 504 超时且节点查无；关闭重开同一 SQLite 并重建发送器后，退避期内不重发，退避后重播与存库逐位一致的完整交易及原哈希，成员与 3 条输入占用不变、无重复批次，节点确认后申请仍关联原哈希并 `confirmed`；
10. `lagging_index_never_reuses_in_flight_batch_inputs`（architecture §5/§7）：索引滞后（仍返回在途批次已花费的代币与普通 CKB cell、不暴露找零输出，且节点 `get_live_cell` 仍报 `live`）时，后续批次仅凭 SQLite `input_occupancies` 跳过在途输入：两批 `broadcast` 与一批 `batched`（发送超时）输入两两不交；6 枚钱包 cell 全部占用后新申请保持 `queued`，索引追平且退避到期后按原字节重播并最终确认。

> 离线测试曾捕获 SDK `InputIterator::clone` 在自定义 collector 未去重时重复产出同一代币 cell 的问题，已在 `VerifiedCellCollector` 中按 `apply_changes` 去重修复。

## 4. 真实 Pudge 试发（专用测试资产）

### 4.1 资产来源（公开渠道）

- cWBTC 热钱包：`ckt1qyqvn8gtu9wdvejdydh4rjgm4ws52eheewusrsurm0`（与本次 CKB 热钱包 `ckt1qyqy72wy46qsqdyanq0g3kh9wqn5us7ttmzs2qm4lw` 不同）；
- cWBTC 公开领取（`https://faucet-cwbtc.ckb.dev/api/claims`，各 100 cWBTC + 200 CKB）：
  - `0x1ea2041f61b89093f5b9579328d994f05840684e77f152910e686c0a361a55d2#0`
  - `0x20ec9baa80f517f7ce8e87d65d498a0bb634f3af7b8160ef351f6ef4ff7ed3e9#0`
- 普通 CKB：`offckb deposit --network testnet <cWBTC热钱包> 10000` → `0xba4f9c6581dbb513afeb0e046bd27a8c97fa8abfe1c35314302239b0b10c2bef#0`（9,999.999 CKB；offckb 临时中转私钥输出直接丢弃，未保存）。

### 4.2 真实批次（一笔交易支付两个 100 cWBTC 收款）

- 流程：先以 `--real-ckb --real-cwbtc --no-sender` 启动专用库，通过正常 `POST /api/claims` 提交两笔本任务测试地址申请（遵守默认 60 秒 IP 冷却与地址冷却），再对同一库开启发送器自动组批、签名、先持久化后广播并确认。
- **交易哈希**：`0xfa05949ae9334cf4732675aae09e98c44a31039b376faa0376689e9e7734900e`
- **Explorer**：https://testnet.explorer.nervos.org/transaction/0xfa05949ae9334cf4732675aae09e98c44a31039b376faa0376689e9e7734900e
- **上链区块 / 确认数**：block `23359621`（核查时 tip `23359648`，27 个确认）；链上 cycles `1,650,824`；签名交易体积 `1134` 字节；`send_attempts = 1`。
- **输入（与 SQLite `input_occupancies` 3 条完全一致）**：
  - `0x20ec9baa…#0`：200 CKB + 100 cWBTC
  - `0x1ea2041f…#0`：200 CKB + 100 cWBTC
  - `0xba4f9c65…#0`：9,999.999 CKB（普通 CKB）
  - 输入容量合计 `10,399.999 CKB`；代币合计 `200 cWBTC`
- **输出**：
  - `[0]` 收款 A（`ckt1qyqvc2c3znvapvzf4cux9cazy8shrf7mpkkqdnp68d`）：`100 cWBTC` @ `200 CKB`
  - `[1]` 收款 B（`ckt1qyqpyrk9f92vf4jgtrmeddflv2hk8hpm2cnqck2dwe`）：`100 cWBTC` @ `200 CKB`
  - `[2]` 代币找零（cWBTC 热钱包）：`0 cWBTC` @ `146 CKB`（精确最小占用容量）
  - `[3]` 普通 CKB 找零（cWBTC 热钱包，无 type、空 data）：`9,853.99897859 CKB`
  - 输出容量合计 `10,399.99897859 CKB`
- **守恒与手续费**：代币 `200 = 100 + 100 + 0` ✓；手续费 `10,399.999 − 10,399.99897859 = 2,141 shannons`（`0.00002141 CKB`，远低于 0.01 CKB 上限）✓；cell deps 为 `f8de…#0(dep_group)` + `bf6f…#0(code)` ✓。
- 完整脱敏数据见 [`../evidence/task-56da5fadf6-real-cwbtc-batch.json`](../evidence/task-56da5fadf6-real-cwbtc-batch.json)。

## 5. 页面与封闭库浏览器验证

将试发库复制到临时目录，以 `--real-ckb --real-cwbtc --no-sender` 对副本启动（发送器完全关闭，不可能产生新广播），用无头 Chromium 运行 `faucet/tests-browser/real-page-check.js`：

- 申请 #1 显示资产 `cWBTC`、金额 `100 cWBTC`、状态 **「已上链」**；
- 副标题为「Pudge 测试网 · 当前支持 CKB 与 cWBTC 真实发放」，交易哈希附指向上述哈希的区块浏览器链接；
- 断言后副本库仍为 `batches=1`、`claims_confirmed=2`、`occupancies=3`，新增广播为 0；
- 截图：[`../evidence/task-56da5fadf6-page-cwbtc-real.png`](../evidence/task-56da5fadf6-page-cwbtc-real.png)。

## 6. 独立只读复核（Pi · Kimi K2.8 Preview）

按任务要求安排独立只读 reviewer（Sentinel，Pi `kimi-for-coding` = K2.8 Preview，xhigh），明确排除 `.secrets/`、私钥文件与敏感日志。复核共三轮，意见及处理结果如下：

| 轮次 | 评审发现 | 严重度 | 处理结果 |
| --- | --- | --- | --- |
| 第 1 轮 | H1：`--pudge-cwbtc-max-fee-ckb` 写入局部 `cwbtc_pudge` 但未传入引擎，独立上限静默失效 | 高 | 已修复：`PudgeRealEngine::connect(ckb_cfg, cwbtc_cfg)` 分离两资产配置，`main.rs` 传入 `&cwbtc_pudge`，新增 `dual_engine_independent_cwbtc_fee_cap` 测试 |
| 第 1 轮 | H2：cWBTC 组批全有或全无，排队量超过单批库存时整队停摆 | 高 | 已修复：新增纯函数 `select_cwbtc_prefix` 按已验证库存取最大可负担前缀组批，其余保持 `queued`，含离线测试 |
| 第 1 轮 | M1：签后收款输出匹配未消费标记，非严格 1-to-1 | 中 | 已修复：`validate_cwbtc_tx` 引入 `matched_flags`，补充同收款人输出截断拒绝测试 |
| 第 1 轮 | M2：仅 CKB 实模式禁用 cWBTC Tab 键盘可达性不完整 | 中 | 初修后于第 2 轮复审发现仍存陷阱，见下行 |
| 第 1 轮 | M3：README 引用的验证报告文件缺失 | 中 | 已补齐本文档及脱敏证据 JSON / 截图 |
| 第 2 轮 | M2 残留：聚焦未开放 cWBTC Tab 后方向键提前返回，纯键盘用户无法切回 CKB | 中（必须改） | 已修复：方向键在全部 Tab 间循环，Home/End 跳首/末可用 Tab；`page-check.js` 新增 5 项路由拦截浏览器断言（含 0 POST 校验） |
| 第 3 轮 | 终审确认 H1/H2/M1/M2/M3 全部闭环 | — | **最终结论：Pass**（无阻断或高危遗留问题；评审受只读限制未独立复跑测试/查链） |

集成最新本地 `main`（`28935bd`，含 Tab Home/End 键盘焦点回归）后，方向键循环、Home/End 跳首末可用 Tab、焦点与 `aria-selected` 一致及地址输入保留全部保留；合并后复跑 `npm run check:mock`（88 项断言）与 `cargo test --locked`（57 项）全部通过。

评审另记录的后续优化项（非本轮阻断）：候选 cell 逐枚 `get_live_cell` 的 RPC 放大可随库存规模优化；SDK `estimate_tx_size=128KB` 仅用于 `check_balance`，最终费用由实际无签名体积与节点 cycles 决定，不影响实发。

## 7. 重启重播离线回归与复核收敛（architecture §6–§7）

- **回归场景**：`restart_after_send_timeout_replays_persisted_cwbtc_tx`（`faucet/tests/pudge_cwbtc.rs`）。真实 `PudgeRealEngine` / `PudgeCwbtcEngine` + `PudgeNode` 接 `127.0.0.1` loopback stub RPC，测试生成 0600 密钥 + 临时隔离 SQLite；2 笔 100 cWBTC 组批签名落库后，首次 `send_transaction` 返回 HTTP 504 超时且节点查无（`get_transaction = null`）。关闭连接池重启发送器并重开同一 SQLite 后：退避期内不重发；退避后重播完整交易与哈希逐位等于存库记录；成员与 3 条输入占用不变、无重复批次；节点确认后申请仍关联原哈希并 `confirmed`。
- **检查结果**：`cargo test --offline --locked --manifest-path faucet/Cargo.toml --test pudge_cwbtc`（9 项通过）、`cargo clippy --offline --locked --manifest-path faucet/Cargo.toml --test pudge_cwbtc`（0 警告）、`cargo test --offline --locked --manifest-path faucet/Cargo.toml`（58 项全部通过）。未复现生产代码缺陷，未修改 `src/`。
- **独立只读复核收敛（Pi `kimi-coding/kimi-for-coding`，Sentinel）**：首轮无阻断/高/中危项，给出 3 项低危可选建议；已采纳 2 项（stub `get_transaction` 按请求哈希与最近重播交易哈希比对一致才返回 committed；成员 `zip` 前补长度相等断言），第 3 项（HTTP 504 纯文本经 SDK 解析错误映射 `Unclear`，与网关超时同变体）保持现状，终审 **Pass**。
- **剩余风险**：仅覆盖本地 loopback stub 与单故障窗口，未验证真实节点传输超时、多批次并发在途恢复及真实 Pudge 广播（需另行授权）。

## 8. 索引滞后与多批在途离线回归（architecture §5/§7）

- **回归场景**：`lagging_index_never_reuses_in_flight_batch_inputs`（`faucet/tests/pudge_cwbtc.rs`）。真实 `PudgeRealEngine` / `PudgeCwbtcEngine` + `PudgeNode` 接 `127.0.0.1` loopback stub RPC，测试生成 0600 密钥 + 临时隔离 SQLite；专用 cWBTC 钱包预置 3 枚 100 cWBTC 代币 cell（#1–#3，各 200 CKB）与 3 枚 10,000 CKB 普通 cell（#4–#6）。新增 `StubIndexLag` 模拟索引滞后：`get_cells` 持续返回花费前快照（含已被在途批次占用的 outpoint）且不暴露找零输出，`get_live_cell` 对已进内存池的 outpoint 仍返回 `live`（实际路径中引擎在 `get_live_cell` 复核前已先按 SQLite `input_occupancies` 跳过这些 outpoint，stub 的 `get_live_cell` 滞后仅作防御性建模）。批次 1（#1+#4）与批次 2（#2+#5）先后 `broadcast` 在途、输入两两不交；批次 3（#3+#6）发送返回 504 超时保持 `batched`，输入亦与前两批不交；6 枚 cell 全部占用后第 4 笔申请在滞后索引仍全量返回 6 枚 live cell 的情况下保持 `queued`，不新建批次、不新增广播、占用恒为 6 条。索引追平（已花费 cell 从索引消失并报 `dead`）且退避到期后，批次 3 按存库原字节/原哈希重播，三批最终全部 `confirmed`。
- **检查结果**：`cargo test --offline --locked --manifest-path faucet/Cargo.toml --test pudge_cwbtc`（10 项通过）、`cargo clippy --offline --locked --manifest-path faucet/Cargo.toml --test pudge_cwbtc`（0 警告）、`cargo test --offline --locked --manifest-path faucet/Cargo.toml`（59 项全部通过）。另做变异验证：临时去掉 `live_candidates` 的 `occupied` 过滤后本测试立即失败（批次 2 因主键冲突无法建批），恢复后全绿。未复现生产代码缺陷，未修改 `src/`。
- **独立只读复核（Pi `kimi-coding/kimi-for-coding`，Sentinel）**：无阻断/高/中危问题，结论 **Pass**；2 项低危建议已采纳（追平后 `get_cells` 同步剔除已花费 cell；注释/文档注明占用过滤先于 `get_live_cell` 生效，且 stub 不模拟找零回补）。
- **剩余风险**：仅覆盖本地 loopback stub 的单钱包串行 tick 索引滞后场景；真实节点索引器/内存池传播延迟、多实例并发 tick 下的真实广播及真实 Pudge 多批在途未在本次离线验证范围内（需另行授权）。
