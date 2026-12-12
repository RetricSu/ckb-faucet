# 双资产水龙头 UI 整体重设计验证记录（task_40b7e631c3）

日期：2026-12-12 · 基线：`main`（`ffdd4af`，已含 cWBTC、库存、容器与键盘回归）

## 范围与边界

- 仅修改同源领取页静态资源 `faucet/static/index.html`、`app.css`、`app.js`
  与浏览器测试 `faucet/tests-browser/page-check.js`（及 README 说明）。
- 未改 Rust/Axum、API 合约、资产规则、额度与发放安全语义；无前端构建链或 UI 框架。
- 设计参考仅取信息组织原则（Alchemy 单动作区、Quicknode 进度层级、旧站额度与 Explorer 核对），
  视觉为原创暖矿物纸面 + 深玉石绿克制配色（OKLCH token），未复制第三方品牌元素。

## 设计要点

- **桌面（≥1024px）**：左侧领取表单 + 右侧申请状态轨的双栏工作台；首屏直接进入双资产领取。
- **窄屏（<1024px，含 768/414/375/320px）**：按「领取 → 结果」纵向单列排列；额度表在 ≤600px 转为卡片式行。
- **状态区**：紧凑四段进度（受理 → 组批 → 广播 → 确认）+ 状态徽标 + 等宽地址/哈希（可复制，
  实模式附区块浏览器链接）；无申请时显示空闲引导，不拆多步提交。
- **额度说明**：仅展示服务端既有公开规则，并注明公共接口不提供实时余额/剩余额度，以服务端校验为准。
- **可访问性**：OKLCH token 实测对比度（正文 15.54:1、辅助说明 6.31–6.69:1、主按钮 6.64:1）；
  保留方向键/Home/End/漫游 tabindex、`:focus-visible` 描边、`prefers-reduced-motion` 降级。

## 自动化与实际命令结果

1. `cd faucet && cargo test --offline --locked`：66 项全部通过（lib 16 + intake 10 + inventory 2 + pudge 18 + pudge_cwbtc 10 + sender 10）。
2. `cd faucet/tests-browser && npm run check:mock`：`page-check.js`（新增桌面双栏工作台、空闲态隐藏、
   四段进度完成、768px 单列无溢出断言）与 `async-check.js` 全部 PASS，退出码 0。
3. 离线实模式只读核对：`examples/pudge_stub` 生成 0600 合成密钥并启动 loopback stub，
   `faucet --real-ckb --real-cwbtc --no-sender` 挂接临时 SQLite（预置 `confirmed` 申请），
   运行 `real-page-check.js`：CKB（`0x15be…63e0`）与 cWBTC（`0xfa05…900e`，`EXPECT_DUAL_ASSETS=1`）
   均输出 `ALL PAGE DISPLAY ASSERTIONS PASSED`。全程未触真实钱包、真实节点或外部网络，无新发放。
4. `git diff --check`：无空白错误。

## 独立只读复核（Sentinel · Pi / Kimi K2.8 Preview）

- 结论：Pass（无阻断或安全问题，确认 Rust 后端零改动）。
- 已采纳并复跑：M1 失败进度不再把第 2 步「组批」单独标红（公共接口将 batched/broadcast
  拒绝统一落库为 `claims.status='failed'`，不暴露失败阶段，改为整体失败轨道并展示具体原因）；
  L1 「查询中」徽标 CSS 选择器修正为 `[data-state="pending"]`；并补充终态拒绝渲染、
  1024px/1023px 临界断点、延迟 `/api/config` 返回后补齐实模式链接的确定性断言，复跑全绿。

## 截图

- `task-40b7e631c3-desktop-mock.png`：1280px 桌面，本地模拟 CKB 已确认状态。
- `task-40b7e631c3-mobile-375.png`：375px 手机，实模式 97 字符全地址 + 66 字符完整哈希 + 区块浏览器链接。
- `task-40b7e631c3-real-cwbtc-desktop.png`：1280px 桌面，实模式 cWBTC 已确认状态。
