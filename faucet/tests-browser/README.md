# 领取页浏览器验证

无头 Chromium（playwright-core，无浏览器下载）对同源领取页的自动化检查。
需要本机已有 Chromium/Chrome（自动探测 `~/Library/Caches/ms-playwright`
的 chromium-**** 或系统 Chrome）。

```sh
npm ci               # 本目录一次性安装 playwright-core
npm run check:real   # 正式实模式回归（推荐）：默认 real-only faucet + loopback stub
npm run check:mock   # 旧 mock 页面回归：显式 --features local-mock 构建并跑两套件
```

## 正式实模式回归（`check:real`）

`check-real.js` 构建**默认（不含 local-mock）**的 `faucet` 二进制与 loopback
`pudge_stub`（`--features local-mock --example pudge_stub`），生成临时 0600 合成
密钥和临时 SQLite，核对正式页面：CKB 测试网标识、无「本地模拟」文案、CKB 与
cWBTC 提交至 `confirmed`（「已上链」+ Pudge 区块浏览器链接），以及 `/api/config`
失败时禁用提交且不回退 mock 文案。结束自动清理子进程和临时目录。

## 旧 mock 浏览器回归（`check:mock`）

`check-mock.js` 以 `cargo build --features local-mock` 构建测试二进制，为
`page-check.js` 与 `async-check.js` 各建一个独立临时 SQLite 数据库和动态空闲端口，
启动本地 mock 服务（基础套件预先领取一笔 cWBTC 测 429；异步套件带
`--mock-ckb-inputs 16`）。运行结束（含失败或 Ctrl+C）只停止自己启动的
服务并删除自己的临时目录；单套件默认超时 240 秒（可用 `CHECK_MOCK_TIMEOUT_MS`
调整），任一套件失败或超时则退出码非 0。

也可以手动单跑某一套件（**必须带 `--features local-mock`**）：

```sh
# 套件 1：基础行为（含桌面双栏工作台、768px 单列堆叠、Tab Home/End 键盘焦点、
# 320px/414px 地址与哈希缩略显示、完整复制及键盘焦点回归、仅 CKB 实模式禁用 Tab 回路）。前置：全新 db + arm 一笔 cWBTC 冷却：
rm -f /tmp/faucet-check.db*
cargo run --features local-mock -- --db /tmp/faucet-check.db --addr 127.0.0.1:3210 \
  --sender-poll-ms 300 --sender-confirm-ms 600
curl -s -X POST 127.0.0.1:3210/api/claims -H 'content-type: application/json' \
  -d '{"asset":"cwbtc","address":"ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz","amount":100,"request_id":"arm-cwbtc-cooldown"}'
node page-check.js       # 截图输出到 /tmp/faucet-wide-cwbtc.png、/tmp/faucet-narrow.png

# 套件 2：异步竞态（32 项断言）。前置：另一个全新 db（不要 arm；
# 本套件消耗 8 个 CKB 模拟输入，库存需加大到 16）：
rm -f /tmp/faucet-async.db*
cargo run --features local-mock -- --db /tmp/faucet-async.db --addr 127.0.0.1:3210 \
  --sender-poll-ms 300 --sender-confirm-ms 600 --mock-ckb-inputs 16
node async-check.js
```

两套件均以退出码 0/1 表示全部通过/有失败，并逐行打印 PASS/FAIL。

### 离线实模式只读复跑（loopback stub + 合成密钥 + `--no-sender`）

无需真实钱包或节点：用 `examples/pudge_stub` 生成 0600 合成密钥并启动本地
Pudge stub，faucet 以 `--real-ckb --real-cwbtc --no-sender` 挂接临时 SQLite
（预置 `confirmed` 批次与申请），即可直接运行 `real-page-check.js` 核对
实模式「已上链」标签、完整哈希与区块浏览器链接（桌面与窄屏均可复用同一方式）。

注意：`page-check.js` 与 `async-check.js` 依赖申请 ID 从 1 开始按序分配，
必须在**全新数据库**上各跑一遍；`4xx` 响应（如 429 展示）会出现在浏览器
console 的 "Failed to load resource" 中，属预期，不算失败。

## 真实模式页面核对（封闭库副本）

`real-page-check.js` 以 `--no-sender` 对真实试发库的临时副本做只读渲染断言。
默认核对既有 CKB 试发哈希；设置 `ASSET=cwbtc EXPECT_DUAL_ASSETS=1` 时同时断言
cWBTC 资产/金额、双资产副标题与区块浏览器链接：

```sh
BASE_URL=http://127.0.0.1:13201 CLAIM_ID=1 ASSET=cwbtc EXPECT_DUAL_ASSETS=1 \
  TX_HASH=0xfa05949ae9334cf4732675aae09e98c44a31039b376faa0376689e9e7734900e \
  SHOT=/tmp/pudge-cwbtc-page.png node real-page-check.js
```
