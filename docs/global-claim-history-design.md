# 全局领取历史：技术方案

状态：方案稿，待实现。只覆盖设计，不含代码改动。

## 1. 目标与范围

- 页面上展示**所有用户**的领取记录（不区分浏览器、地址、IP），按时间倒序，支持分页。
- 位置：`index.html` 中 `.workbench`（领取卡片 + 我的领取）之后、`#rules`（额度规则 / 常见问题）之前，单独一个全宽 section。
- 两种资产（CKB、cWBTC）都展示，可按资产筛选。
- 现有「我的领取」（localStorage 驱动）保持不变，两者互不依赖。

不做：搜索地址、导出、总数统计、运维视角的批次详情（`rejection_reason`、`last_rpc_outcome` 等不对外）。

## 2. 结论：数据库不需要新表

现有数据已完整覆盖需求：

| 需要展示 | 来源 |
| --- | --- |
| 序号、资产、地址、数量、申请时间 | `claims.id / asset / address / amount_base / created_at` |
| 状态 | `claims.status`（`queued → batched → broadcast → confirmed`，或 `failed`） |
| 交易哈希、上链时间 | `claims.batch_id → batches.tx_hash / confirmed_at`（整批共享一个哈希） |
| 被拒批次 | `batches.rejected_at IS NOT NULL` → 显示为 `rejected`（与 `GET /api/claims/{id}` 的 `claim_json` 口径一致） |

唯一建议的迁移是一条索引（仅在实现「按资产筛选」时需要）：

```sql
-- faucet/migrations/0005_claim_history_index.sql
-- 全局领取历史按资产筛选 + id 倒序 keyset 分页（docs/global-claim-history-design.md）。
CREATE INDEX IF NOT EXISTS idx_claims_asset_id ON claims (asset, id);
```

说明：
- 不筛选资产时直接走 `claims` 的 rowid（`id INTEGER PRIMARY KEY`），无需索引。
- 已应用的迁移有 checksum 校验，**只能新增 0005**，不要改 0001–0004。
- `batches` 通过主键 `id` 关联，LEFT JOIN 无额外成本。

## 3. 后端 API

### 3.1 接口

```
GET /api/claims/history?limit=20&before=<id>&asset=ckb|cwbtc
```

| 参数 | 规则 |
| --- | --- |
| `limit` | 可选，默认 20，范围 1–50，超出按 50 截断，非数字返回 400 `invalid_request` |
| `before` | 可选，游标：只返回 `id < before` 的记录；首页不传 |
| `asset` | 可选，`ckb` / `cwbtc`；其它值返回 400 |

路由注册在 `routes.rs::router_with_proxy_hops` 中，与 `/api/claims/{id}` 并列（不要放进 `route_layer(ProxyHops)` 之前的 POST 分组）。axum 0.8（matchit）静态段优先于参数段，`/api/claims/history` 不会被 `{id}` 匹配，与注册顺序无关；仍需加一条测试锁定（若误落到 `{id}`，`i64` 解析失败会返回 400）。

### 3.2 响应

```json
{
  "items": [
    {
      "id": 1234,
      "asset": "ckb",
      "address": "ckt1qzda…",
      "amount": 10000,
      "amount_base": 10000,
      "status": "confirmed",
      "batch_status": "confirmed",
      "tx_hash": "0x…",
      "created_at": 1796054400,
      "confirmed_at": 1796054460
    }
  ],
  "next_before": 1215
}
```

- `next_before`：本页最后一条的 `id`；当返回条数 < `limit` 时为 `null`（没有下一页）。实现上建议查询 `limit + 1` 条来精确判断是否还有下一页，避免最后一页多一次空请求。
- `amount` 换算与 `claim_json` 一致（cWBTC 除以 `CWBTC_BASE_UNIT`）。建议把 `claim_json` 中金额 / `batch_status` 推导抽成共用函数，避免两处口径漂移。
- **不返回**：`source_ip`、`request_id`（幂等键，泄露后可被他人用来探测/冲突）、`lock_*`、`rejection_reason`、`batch_id`。

### 3.3 查询

```sql
SELECT c.id, c.asset, c.address, c.amount_base, c.status, c.created_at,
       b.tx_hash, b.status AS b_status, b.rejected_at, b.confirmed_at
FROM claims c
LEFT JOIN batches b ON b.id = c.batch_id
WHERE (?1 IS NULL OR c.asset = ?1)
  AND (?2 IS NULL OR c.id < ?2)
ORDER BY c.id DESC
LIMIT ?3;            -- 传 limit + 1
```

`(?1 IS NULL OR …)` 写法可能让 SQLite 规划器放弃索引；实现时建议按是否有 `asset` / `before` 拼两到四个固定 SQL 分支，并用 `EXPLAIN QUERY PLAN` 确认走 `idx_claims_asset_id` / rowid 范围扫描，而不是全表扫描。

建议在 `lib.rs` 新增 `pub async fn list_claim_history(state, asset: Option<Asset>, before: Option<i64>, limit: u32) -> SubmitResult<Vec<HistoryRow>>`，handler 只做参数校验与 JSON 组装，与现有 `get_claim` 的分层一致。

### 3.4 为什么用 keyset（游标）分页而不是 page/offset

- 新领取不断插入到头部，`OFFSET` 翻页会出现重复或漏条；`id < before` 稳定。
- `OFFSET` 深翻页需要扫描并丢弃前 N 行；keyset 每页都是索引范围扫描，成本恒定。
- 不提供总数 / 总页数：`COUNT(*)` 随表增长变慢且对用户价值低。UI 用「加载更多」而不是页码。

### 3.5 负载与滥用

- 公开接口、无鉴权（与 `GET /api/claims/{id}` 一致；`id` 本来就是自增公开的，地址和交易在链上也公开，不新增实质暴露面）。
- `limit` 上限 50 限制单次成本；SQLite WAL 下只读查询不阻塞发送器写事务。
- 首页可选加 2–5 秒进程内缓存（按 `asset` 区分 key），抵消多人同时轮询；首版可以不做，观察到压力再加。
- 访问日志：该路径是正常 info 级日志；若轮询导致日志过多，可把它加入 `is_low_noise_path`（降为 debug）。

## 4. 前端

### 4.1 结构（`index.html`）

在 `</div>`（`.workbench` 结束）与 `<div class="details-grid" id="rules">` 之间插入：

```html
<section class="history-panel" id="history" aria-labelledby="history-title">
  <div class="history-head">
    <h2 id="history-title" data-i18n="history.title">领取记录</h2>
    <div class="history-filter" role="tablist">  <!-- 全部 / CKB / cWBTC -->
  </div>
  <ul class="history-list" id="history-list"></ul>   <!-- 或 table，桌面端表格、移动端卡片 -->
  <p class="history-empty" id="history-empty" hidden data-i18n="history.empty">暂无领取记录</p>
  <div class="history-error" id="history-error" role="alert" hidden></div>
  <button type="button" id="history-more" class="secondary" data-i18n="history.more" hidden>加载更多</button>
</section>
```

每行字段：资产图标 + 数量、地址（中间截断，如 `ckt1qzda…h2ctv4n4g`，`title` 放完整值，可复制）、状态徽标（复用 `shortStatusLabel` 与 `step.*` 文案及 `data-state` 配色）、相对时间（复用现有时间格式化）、交易哈希（截断）。

- 实模式（`service.explorer` 非空）且有 `tx_hash`：哈希链接到 `${explorer}/transaction/${tx_hash}`，与 `renderClaim` 中拼接方式一致。
- 模拟模式：哈希不加链接，并沿用「本地模拟」提示口径，不要把模拟哈希呈现成真实交易。
- 若 `/api/config` 显示 cWBTC 未开放，筛选里仍可保留 cWBTC（历史数据可能存在），或直接隐藏——实现时与产品确认，默认保留。

### 4.2 行为（`app.js`）

- 状态：`historyItems`、`historyNextBefore`、`historyAsset`、`historyLoading`。
- 首次加载：页面初始化（`/api/config` 返回后，以便知道 explorer）请求首页。
- 「加载更多」：带 `before=historyNextBefore` 追加；`next_before === null` 时隐藏按钮。按 `id` 去重。
- 切换筛选：清空列表，重新取首页。
- 刷新：
  - 本页用户领取提交成功后，刷新首页一次（让自己的记录立即出现）。
  - 定时刷新只拉**首页**，间隔 15–30 秒，仅在 `document.visibilityState === "visible"` 时执行；用新首页按 `id` 合并到列表头部，已加载的后续页保留。已显示行的状态变化（如 broadcast → confirmed）由首页刷新覆盖；更早的行不追踪状态，可接受。
  - 用户已经点了多次「加载更多」时也只刷新首页，不重拉全部。
- 失败处理：首页失败显示错误 + 重试按钮；「加载更多」失败只在按钮旁提示，不清空已有数据。
- i18n：所有新文案同时加入 `I18N.zh` 与 `I18N.en`（`history.title / empty / more / loading / error / filterAll / colAddress / colAmount / colStatus / colTime / colTx`）。
- 安全：地址、哈希等均经 `escapeHtml` 输出，与现有渲染保持一致。

### 4.3 样式（`app.css`）

- 新增 `.history-panel`，宽度与 `.workbench` / `.details-grid` 对齐，复用现有卡片的边框、圆角、间距 token。
- ≥ 821px：表格式行布局；≤ 820px（与 `.details-grid` 断点一致）：每条记录折成两行卡片；≤ 380px 隐藏哈希列，只保留状态。
- 等宽字体显示地址和哈希，避免截断后宽度抖动。

## 5. 测试与验收

后端（`faucet/tests/` 新增 `history.rs` 或并入 `intake.rs`）：
1. 空库返回 `items: []`、`next_before: null`。
2. 插入 N 条（混合两种资产），按 `limit` 逐页翻完：无重复、无遗漏、严格 id 倒序。
3. 翻页过程中插入新记录，后续页结果不受影响（keyset 稳定性）。
4. `asset` 过滤正确；非法 `asset` / `limit=0` / `limit=abc` / 非数字 `before` 返回 400；`limit=500` 被截断为 50。
5. 响应不含 `source_ip`、`request_id`。
6. 已组批 / 已确认 / 被拒批次的 `tx_hash`、`batch_status`、`confirmed_at` 与 `GET /api/claims/{id}` 一致。
7. `GET /api/claims/history` 不会被 `/api/claims/{id}` 路由吞掉。
8. （可选）`EXPLAIN QUERY PLAN` 断言不出现 `SCAN claims`。

前端（`faucet/tests-browser/`，扩展 `check-mock.js`）：
1. 模拟模式下提交一笔，历史区出现该记录且无 explorer 链接。
2. 多于一页时「加载更多」可用，最后一页按钮消失。
3. 筛选切换、空状态、接口失败重试。
4. 375 / 768 / 1280 三个宽度截图，确认位置在领取区之下、规则/FAQ 之上。

## 6. 实现顺序建议

1. 迁移 0005 + `lib.rs` 查询函数 + handler + 后端测试。
2. 前端 HTML/CSS/JS + i18n。
3. 浏览器检查脚本与截图证据（沿用 `evidence/` 命名习惯）。
4. 在 `docs/architecture.md` §6 或 `faucet/README.md` 的 API 列表中补一行新接口。

预估：后端 1–2 小时，前端 2–3 小时，测试与证据 1 小时。

## 7. 已定决策（2026-12-16）

1. 地址**不脱敏**：后端返回完整 `address`（如提交时原样），前端中间截断显示，`title` 带完整值。（用户确认）
2. **展示全部状态**（queued / batched / broadcast / confirmed / failed / rejected），不做状态过滤参数。
3. **做资产筛选**（全部 / CKB / cWBTC），因此需要迁移 0005 索引。cWBTC 未开放时筛选项仍保留。
4. 首页定时刷新间隔 **20 秒**，仅页面可见时执行；首版**不做**服务端缓存，也不把该路径改为低噪声日志。
