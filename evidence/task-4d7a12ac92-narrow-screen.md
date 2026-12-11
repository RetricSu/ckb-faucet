# 领取页 320px / 414px 窄屏回归验证记录（task_4d7a12ac92）

范围：仅在同源领取页既有基础套件 `faucet/tests-browser/page-check.js` 新增 320px / 414px
长 Pudge 地址（97 字符 CKB2021 全地址）与完整交易哈希（66 字符 `0x` 前缀）回归，
复用 `page.route` 局部响应注入实模式配置与已确认申请，不触真实钱包/节点、不写数据库，
未改页面 CSS / 业务 / 后端 / API，未增依赖或新套件。

## 独立只读审阅（Sentinel · Pi / Kimi K2.8 Preview）

- 首轮审阅 `cce58f1`：**Pass，无阻断项**。
- 已采纳建议并复跑：
  1. `#status dd.mono` 补齐与哈希一致的 `isVisible()` + `scrollWidth/scrollHeight` 未裁切检查；
  2. 焦点遍历前显式等待 `.hash-row a[href^="https://testnet.explorer.nervos.org/transaction/"]`，
     消除 `/api/config` 与 `/api/claims/1` 并发到达顺序的理论竞态；
  3. 注释地址长度由 101 更正为实际 97 字符。
- 记录后续项（不在本单改动）：`app.js` 中 `/api/config` 晚于申请返回时不会重渲染已确认状态区
  （既有业务行为，本单不动 `app.js`）。

## 变异验证（临时去掉 `.mono` 的 `overflow-wrap:anywhere; word-break:break-all`，已还原）

新增断言按预期捕获换行缺失导致的裁切与逐元素横向溢出（退出码 1，CSS 已还原）：

```text
Compiling faucet v0.1.0 (/Users/retric/Library/Application Support/ctx/ctx-desktop-v0/worktrees/task_4d7a12ac92/ckb-testnet-faucet/faucet)
=== page-check.js ===
PASS index loads
PASS default CKB tab
PASS ckb amounts visible
PASS cwbtc amounts hidden
PASS Fiber guide hidden on CKB tab
PASS mock banner visible
PASS empty address blocked
PASS empty address msg
PASS mainnet prefix blocked client-side
PASS CKB reaches confirmed — http://127.0.0.1:60925/#claim=2
PASS mock hash shown
PASS no chain/explorer link
PASS hash label notes local mock
PASS copy hash to clipboard
PASS cwbtc tab selected
PASS address kept after switch
PASS fixed amount shown
PASS URL updated
PASS 429 quota message shown — 额度暂时不可用（429）：quota exceeded: cwbtc per-address cooldown is 1
PASS arrow key switches tab
PASS refresh restores claim
PASS address restored
PASS same params reuses claim id — id 2
PASS changed params new claim — new id 3
PASS no horizontal scroll @375 — scrollWidth=375
PASS hash fits @375
FAIL long Pudge address visible @320
FAIL full tx hash visible @320
PASS keyboard focus visible @320 — tab-ckb → address → amount → submit → copy → 区块浏览器
PASS copy full tx hash @320
PASS copy long address @320
FAIL no content overflow @320 — root scrollWidth=320 | div#claim-panel scrollWidth=778>292 | section#status.status scrollWidth=775>288 | dl scrollWidth=759>256 | dd.mono scrollWidth=759>256 | dd scrollWidth=517>256 | div.hash-row scrollWidth=517>256 | span.mono scrollWidth=517>256
FAIL long Pudge address visible @414
FAIL full tx hash visible @414
PASS keyboard focus visible @414 — tab-ckb → address → amount → submit → copy → 区块浏览器
PASS copy full tx hash @414
PASS copy long address @414
FAIL no content overflow @414 — root scrollWidth=414 | div#claim-panel scrollWidth=778>386 | section#status.status scrollWidth=775>382 | dl scrollWidth=759>350 | dd.mono scrollWidth=759>350 | dd scrollWidth=517>350 | div.hash-row scrollWidth=517>350 | span.mono scrollWidth=517>281
PASS deep link cwbtc tab
PASS Fiber guide visible on cwbtc deep link
PASS Fiber guide href unchanged — https://www.fiber.world/docs/build/cwbtc-payment
PASS focus visible on input — solid
PASS no console errors
6 FAILURES
=== page-check.js: FAIL (exit 1) ===
=== async-check.js ===
PASS cWBTC confirmed in browser — {"cwbtc|ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz|100":{"requestId":"d52dd65a-0253-426c-ab90-6086bbdb1ca4","claimId":1}}
PASS cwbtc hash copyable
PASS A: id recorded under submit snapshot params — {"ckb|ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz|10000":{"requestId":"e971d0cc-7ad8-453d-a6ce-0c0651db6b38","claimId":2}}
PASS A: no claim id leaked to post-submit params
PASS A: status shows snapshot address
PASS A: status shows snapshot asset CKB
PASS A: url keeps ?asset= and #claim= — http://127.0.0.1:60947/?asset=cwbtc#claim=2
PASS A: tab switch preserves #claim= — http://127.0.0.1:60947/#claim=2
PASS A: refresh restores snapshot claim
PASS A: refresh refills snapshot address
PASS A: refresh refills snapshot asset
PASS B: in-flight guard sends exactly one POST — posts=1
PASS B: single claim created
PASS C: first submit accepted
PASS C: two POSTs made — bodies=2
PASS C: retry reuses same request_id (no storage) — 653d143d-c4aa-4046-bbb3-84e8bc7a5c4c vs 653d143d-c4aa-4046-bbb3-84e8bc7a5c4c
PASS C: retry deduped to same claim
PASS C: refresh falls back to hash restore
PASS D: new claim takes over UI
PASS D: stale response does not overwrite — 申请 #6
PASS D: stale poll not rescheduled — GET /5 count=1
PASS E: refresh restores most recently accepted id — 申请 #6
PASS F: network failure shows retry note
PASS F: polling recovers to confirmed
PASS F: retried after failure — GET /7 count=2
PASS G: old claim accepted
PASS G: init restore GET held — GET /8 count=1
PASS G: new claim takes over while restore in flight
PASS G: stale restore does not overwrite UI — 申请 #9
PASS G: stale restore does not backfill form
PASS G: stale restore not rescheduled — GET /8 count=1
PASS H: slow body cannot re-enter submit — posts=1
PASS H: single claim tracked
ALL PASS
=== async-check.js: PASS ===
=== Summary ===
FAIL page-check.js (exit 1)
PASS async-check.js (exit 0)
```

## 正常复跑（`cd faucet/tests-browser && npm run check:mock`，退出码 0）

```text
> faucet-tests-browser@0.1.0 check:mock
> node check-mock.js

   Compiling faucet v0.1.0 (/Users/retric/Library/Application Support/ctx/ctx-desktop-v0/worktrees/task_4d7a12ac92/ckb-testnet-faucet/faucet)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 2.28s

=== page-check.js ===
PASS index loads
PASS default CKB tab
PASS ckb amounts visible
PASS cwbtc amounts hidden
PASS Fiber guide hidden on CKB tab
PASS mock banner visible
PASS empty address blocked
PASS empty address msg
PASS mainnet prefix blocked client-side
PASS CKB reaches confirmed — http://127.0.0.1:61008/#claim=2
PASS mock hash shown
PASS no chain/explorer link
PASS hash label notes local mock
PASS copy hash to clipboard
PASS cwbtc tab selected
PASS address kept after switch
PASS fixed amount shown
PASS URL updated
PASS 429 quota message shown — 额度暂时不可用（429）：quota exceeded: cwbtc per-address cooldown is 1
PASS arrow key switches tab
PASS refresh restores claim
PASS address restored
PASS same params reuses claim id — id 2
PASS changed params new claim — new id 3
PASS no horizontal scroll @375 — scrollWidth=375
PASS hash fits @375
PASS long Pudge address visible @320
PASS full tx hash visible @320
PASS keyboard focus visible @320 — tab-ckb → address → amount → submit → copy → 区块浏览器
PASS copy full tx hash @320
PASS copy long address @320
PASS no content overflow @320
PASS long Pudge address visible @414
PASS full tx hash visible @414
PASS keyboard focus visible @414 — tab-ckb → address → amount → submit → copy → 区块浏览器
PASS copy full tx hash @414
PASS copy long address @414
PASS no content overflow @414
PASS deep link cwbtc tab
PASS Fiber guide visible on cwbtc deep link
PASS Fiber guide href unchanged — https://www.fiber.world/docs/build/cwbtc-payment
PASS focus visible on input — solid
PASS no console errors

ALL PASS
=== page-check.js: PASS ===

=== async-check.js ===
PASS cWBTC confirmed in browser — {"cwbtc|ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz|100":{"requestId":"6f9a9e66-84b3-42e8-88ac-322940f7c9cf","claimId":1}}
PASS cwbtc hash copyable
PASS A: id recorded under submit snapshot params — {"ckb|ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz|10000":{"requestId":"cd492b1a-bd54-4110-b42c-49e46833ab7c","claimId":2}}
PASS A: no claim id leaked to post-submit params
PASS A: status shows snapshot address
PASS A: status shows snapshot asset CKB
PASS A: url keeps ?asset= and #claim= — http://127.0.0.1:61039/?asset=cwbtc#claim=2
PASS A: tab switch preserves #claim= — http://127.0.0.1:61039/#claim=2
PASS A: refresh restores snapshot claim
PASS A: refresh refills snapshot address
PASS A: refresh refills snapshot asset
PASS B: in-flight guard sends exactly one POST — posts=1
PASS B: single claim created
PASS C: first submit accepted
PASS C: two POSTs made — bodies=2
PASS C: retry reuses same request_id (no storage) — 11eb7570-511b-46d2-9c7c-2dfbaef1bf7a vs 11eb7570-511b-46d2-9c7c-2dfbaef1bf7a
PASS C: retry deduped to same claim
PASS C: refresh falls back to hash restore
PASS D: new claim takes over UI
PASS D: stale response does not overwrite — 申请 #6
PASS D: stale poll not rescheduled — GET /5 count=1
PASS E: refresh restores most recently accepted id — 申请 #6
PASS F: network failure shows retry note
PASS F: polling recovers to confirmed
PASS F: retried after failure — GET /7 count=2
PASS G: old claim accepted
PASS G: init restore GET held — GET /8 count=1
PASS G: new claim takes over while restore in flight
PASS G: stale restore does not overwrite UI — 申请 #9
PASS G: stale restore does not backfill form
PASS G: stale restore not rescheduled — GET /8 count=1
PASS H: slow body cannot re-enter submit — posts=1
PASS H: single claim tracked

ALL PASS
=== async-check.js: PASS ===

=== Summary ===
PASS page-check.js (exit 0)
PASS async-check.js (exit 0)
```
