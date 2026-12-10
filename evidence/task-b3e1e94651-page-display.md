# 真实 Pudge 模式：同一已确认哈希的页面/API 显示证据（只读复跑）

日期：2026-12-10 · 工作区：task_b3e1e94651（ckb-testnet-faucet）
前提：试发已完成的专用测试库 `faucet/pudge-real-demo.db`（批次 1 已上链，
`meta.sender_mode=pudge-ckb-real`）。本次复跑**只读展示、未产生新发放**：
服务重启后发送器对 confirmed 批次只做幂等对账，申请 2 因余额不足保持 queued，
`batches` 行数、占用行数与重启前完全一致（见下方核对输出）。

## 复跑命令

```sh
cd faucet
./target/debug/faucet --real-ckb --db pudge-real-demo.db --addr 127.0.0.1:13001 \
  --pudge-secrets ../.secrets/faucet-pudge.json
curl -s http://127.0.0.1:13001/api/config
curl -s http://127.0.0.1:13001/api/claims/1
curl -s http://127.0.0.1:13001/api/claims/2
```

## 实测输出（2026-12-10 抓取）

```text
$ curl -s http://127.0.0.1:13001/api/config
{"explorer":"https://testnet.explorer.nervos.org","mode":"pudge-real","network":"ckb_testnet"}

$ curl -s http://127.0.0.1:13001/api/claims/1
{"address":"ckt1qyqz0sgu6r3kn9tascuqtcwwtmk8fkaeckfslnz30q","amount":10000,"amount_base":10000,
 "asset":"ckb","batch_id":1,"batch_status":"confirmed","created_at":1796887042,"id":1,
 "rejection_reason":null,"request_id":"task-b3e1e94651-r1","status":"confirmed",
 "tx_hash":"0x15be07d7ae3e21ea521963a28a25d7958e9a01478bc36b4c096cfeb094b263e0"}

$ curl -s http://127.0.0.1:13001/api/claims/2
{"address":"ckt1qyqt4q4plunqeglnpc59y553xetw3z3jdexqfy708k","amount":10000,"amount_base":10000,
 "asset":"ckb","batch_id":null,"batch_status":null,"created_at":1796887042,"id":2,
 "rejection_reason":null,"request_id":"task-b3e1e94651-r2","status":"queued","tx_hash":null}
```

## 页面标签逻辑（app.js 按 /api/config 渲染，静态核对）

- `service.mode == "pudge-real"` 时：`STATUS_LABELS.confirmed = "已上链"`（mock 默认原文案
  「已上链（本地模拟）」不变），交易哈希附 `https://testnet.explorer.nervos.org/transaction/`
  链接与「Pudge（ckb_testnet）链上交易，可在区块浏览器核对。」提示。
- 因此申请 1 在实模式页面显示为：**已上链**，哈希 `0x15be07d7…63e0`，带区块浏览器链接。

## 真实浏览器渲染断言（2026-12-10，无头 Chromium，playwright-core）

封闭发送路径：`pudge-real-demo.db`（含 WAL/SHM）复制到临时副本，服务以 `--real-ckb
--no-sender` 对副本运行（发送器完全关闭，queued 申请不可能被消费、不会有任何广播），
浏览器打开 `/#claim=1` 等待状态渲染。脚本：`faucet/tests-browser/real-page-check.js`
（复跑前需 `cd faucet/tests-browser && npm ci`）。

实测断言输出：

```json
{
 "label": "已上链",
 "href": "https://testnet.explorer.nervos.org/transaction/0x15be07d7ae3e21ea521963a28a25d7958e9a01478bc36b4c096cfeb094b263e0",
 "txShown": "0x15be07d7ae3e21ea521963a28a25d7958e9a01478bc36b4c096cfeb094b263e0",
 "banner": "当前为 Pudge 测试网真实发放模式（ckb_testnet）：…",
 "okLabel": true, "okLink": true, "okHash": true, "okBanner": true
}
ALL PAGE DISPLAY ASSERTIONS PASSED
```

渲染截图：`task-b3e1e94651-page-real-mode.png`（页面横幅=实模式文案，状态=「已上链」，
哈希=0x15be07d7…63e0，链接指向该哈希的区块浏览器交易页）。

封闭核对（页面断言后查询副本库）：`batches (1,)`、`claims [(1,'confirmed'),(2,'queued')]`
——无任何新批次、无新广播，申请 2 原样排队。

## 只读核对（服务运行一个轮询周期后查询测试库）

```text
batches: [(1, 'confirmed', '0x15be07d7ae3e21ea521963a28a25d7958e9a01478bc36b4c096cfeb094b263e0')]
claims: [(1, 'confirmed'), (2, 'queued')]
occupancies: (2,)
```

无任何新批次、无新交易广播；申请 2 仍因余额（9,999.999 CKB）不足一笔最低档而安全排队。
