/* 领取页浏览器验证 — 基础行为套件
 *
 * 覆盖：页面加载、默认 CKB Tab、?asset=cwbtc 深链、双资产金额展示、客户端
 * 基本检查、CKB 提交到 mock confirmed、模拟哈希可复制且无链上链接、429 展示及 Issue 联系方式链接、
 * 桌面双栏工作台与空闲态切换、四段进度完成、1024px/1023px 临界断点、
 * Tab 键盘操作（方向键 / End / Home、焦点与 aria-selected 一致）、切换保留地址、
 * URL 更新、刷新经 hash 恢复、同参数再次领取生成新申请、
 * 窄屏 375px 无横向滚动、768px 单列堆叠、终态拒绝渲染、延迟 /api/config 重渲染、
 * 320px/414px 下地址和交易哈希的缩略显示与完整复制/逐元素无横向溢出/键盘焦点可见回归。
 *
 * 前置条件（全新数据库 + arm 一笔 cWBTC 占住 60 秒 IP 冷却，用于验证 429 展示）：
 *   rm -f /tmp/faucet-check.db*
 *   cargo run -- --db /tmp/faucet-check.db --addr 127.0.0.1:3210 \
 *     --sender-poll-ms 300 --sender-confirm-ms 600
 *   curl -s -X POST 127.0.0.1:3210/api/claims -H 'content-type: application/json' \
 *     -d '{"asset":"cwbtc","address":"ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz","amount":100,"request_id":"arm-cwbtc-cooldown"}'
 *
 * 运行：npm i playwright-core && node page-check.js
 * 可用 FAUCET_BASE 覆盖目标地址（默认 http://127.0.0.1:3210）。
 */
const fs = require("fs");
const path = require("path");
const os = require("os");
const { chromium } = require("playwright-core");

const BASE = process.env.FAUCET_BASE || "http://127.0.0.1:3210";
const ADDR = "ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz";
// FULL_DATA_LEGACY from src/address.rs is valid for CKB but not cWBTC.
const DATA_ADDR = "ckt1q2da0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xw32at4w46h2at4w46h2at4w46h2at4w46kvdzdmj";
const STATUS_HASH = '#status [data-copy-value]:not([data-copy-value^="ckt1"])';
const STATUS_ADDRESS = '#status [data-copy-value^="ckt1"]';
const FIBER_GUIDE_URL = "https://www.fiber.world/docs/build/cwbtc-payment";
// 97 字符 CKB2021 全地址 + 66 字符（0x 前缀）完整 Pudge 交易哈希（取自 address.rs / 试发证据）
const LONG_ADDR = "ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsqdt4w46h2at4w46h2at4w46h2at4w46h2ctv4n4g";
const FULL_TX_HASH = "0x15be07d7ae3e21ea521963a28a25d7958e9a01478bc36b4c096cfeb094b263e0";

function findChromium() {
  const candidates = [];
  const cache = path.join(os.homedir(), "Library/Caches/ms-playwright");
  if (fs.existsSync(cache)) {
    const dirs = fs.readdirSync(cache).filter((d) => d.startsWith("chromium")).sort().reverse();
    for (const d of dirs) {
      candidates.push(path.join(cache, d, "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"));
      candidates.push(path.join(cache, d, "chrome-mac/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"));
    }
  }
  candidates.push("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
  for (const c of candidates) if (fs.existsSync(c)) return c;
  throw new Error("no Chromium/Chrome found");
}

const results = [];
const ok = (name, cond, extra = "") => {
  results.push(`${cond ? "PASS" : "FAIL"} ${name}${extra ? " — " + extra : ""}`);
};

async function checkCopy(page, button, expected, name) {
  await button.click();
  await button.and(page.locator(".is-copied")).waitFor({ timeout: 3000 });
  const copied = await page.evaluate(() => navigator.clipboard.readText());
  ok(name, copied === expected && (await button.getAttribute("data-tooltip")).includes("已复制"));
}

(async () => {
  const browser = await chromium.launch({ executablePath: findChromium() });
  const ctx = await browser.newContext({ viewport: { width: 1100, height: 900 } });
  const page = await ctx.newPage();
  const consoleErrors = [];
  page.on("pageerror", (e) => consoleErrors.push(String(e)));
  page.on("console", (m) => { if (m.type() === "error") consoleErrors.push(m.text()); });
  const fiberGuide = page.locator(`#amount-cwbtc a[href="${FIBER_GUIDE_URL}"]`);

  // 1. 首页加载、默认 CKB Tab
  await page.goto(BASE + "/");
  await page.waitForSelector('#mode-pill[data-mode="local-mock"]');
  ok("index loads", await page.locator("h1").textContent() === "CKB 测试网水龙头");
  ok("default CKB tab", (await page.locator("#tab-ckb").getAttribute("aria-selected")) === "true");
  ok("ckb amounts visible", await page.locator("#amount-ckb").isVisible());
  ok("cwbtc amounts hidden", !(await page.locator("#amount-cwbtc").isVisible()));
  ok("Fiber guide hidden on CKB tab", !(await fiberGuide.isVisible()));
  ok("mode banner visible", await page.locator(".mode-banner").isVisible());

  // 2. Inline validation gates submission before a claim can be sent.
  const submit = page.locator("#submit");
  const feedback = page.locator("#address-feedback");
  ok("empty address disables submit without an error", await submit.isDisabled() && await feedback.isHidden());
  const address = page.locator("#address");
  await address.fill("ckt1qqqqqqqq");
  ok("partial address stays quiet while editing", await submit.isDisabled() && await feedback.isHidden());
  await address.blur();
  ok("partial address shows an error after blur", await submit.isDisabled() && await feedback.isVisible()
    && (await feedback.textContent()).includes("地址不完整") && await address.getAttribute("aria-invalid") === "true");
  await address.fill("");
  await address.blur();
  ok("clearing a partial address clears the error", await submit.isDisabled() && await feedback.isHidden()
    && await address.getAttribute("aria-invalid") === null);
  for (const [invalid, hint] of [["ckb1qqqqbad", "ckt1"], [ADDR.slice(0, -1) + "q", "校验和"]]) {
    await page.fill("#address", invalid);
    ok("invalid address blocked: " + hint, await submit.isDisabled() && await feedback.isVisible()
      && (await feedback.textContent()).includes(hint)
      && await page.getAttribute("#address", "aria-invalid") === "true");
  }
  await page.fill("#address", DATA_ADDR);
  ok("CKB accepts a valid data lock", await submit.isEnabled() && await feedback.isHidden());
  await page.click("#tab-cwbtc");
  ok("cWBTC revalidates the same address", await submit.isDisabled() && await feedback.isVisible()
    && (await feedback.textContent()).includes("secp256k1")
    && (await page.getAttribute("#address", "placeholder")).includes("secp256k1"));
  await page.click("#tab-ckb");
  ok("returning to CKB clears the lock error", await submit.isEnabled() && await feedback.isHidden());
  ok("quota rules shown inline", await page.locator("#amount-ckb .quota-inline").isVisible());

  // 3. CKB 完整流程：提交 → queued → confirmed
  await page.fill("#address", ADDR);
  await page.check('input[name="amount"][value="10000"]');
  await page.click("#submit");
  await page.waitForSelector("#status:not([hidden])");
  await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 8000 });
  const claimUrl = page.url();
  const ckbState = await page.locator("#status .state").getAttribute("data-state");
  const ckbHash = await page.locator(STATUS_HASH).getAttribute("data-copy-value");
  ok("CKB reaches confirmed", ckbState === "confirmed", claimUrl);
  ok("mock hash shown", /^[0-9a-f]{64}$/.test(ckbHash));
  ok("no chain/explorer link", (await page.locator("#status a").count()) === 0);
  ok("hash label notes local mock", (await page.locator("#status .hash-hint").textContent()).includes("本地模拟"));

  // 4. 复制按钮
  await ctx.grantPermissions(["clipboard-read", "clipboard-write"]);
  await checkCopy(page, page.locator(STATUS_HASH), ckbHash, "copy mock hash with confirmation");

  // 4b. 桌面双栏工作台：表单与状态轨同排等高、确认后四段进度全部完成，顶部展示本浏览器记录
  await page.setViewportSize({ width: 1280, height: 900 });
  const idleCtx = await browser.newContext({ viewport: { width: 1280, height: 900 } });
  const idlePage = await idleCtx.newPage();
  await idlePage.goto(BASE + "/");
  await idlePage.waitForSelector("#claim-form");
  const idleLayout = await idlePage.evaluate(() => {
    const form = document.querySelector(".claim-card").getBoundingClientRect();
    const rail = document.querySelector(".status-rail").getBoundingClientRect();
    return {
      emptyVisible: !document.querySelector("#status-empty").hidden,
      equalHeight: Math.abs(form.height - rail.height) <= 1.5 && Math.abs(form.bottom - rail.bottom) <= 1.5,
      diff: Math.abs(form.height - rail.height),
    };
  });
  ok("desktop idle state visible and equal card height", idleLayout.emptyVisible && idleLayout.equalHeight, `diff=${idleLayout.diff}`);
  await idleCtx.close();
  await page.goto(claimUrl);
  await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed");
  const workbenchLayout = await page.evaluate(() => {
    const form = document.querySelector(".claim-card").getBoundingClientRect();
    const rail = document.querySelector(".status-rail").getBoundingClientRect();
    const recent = document.querySelector("#recent-claims").getBoundingClientRect();
    const status = document.querySelector("#status").getBoundingClientRect();
    return {
      sameRow: Math.abs(form.top - rail.top) < 2 && rail.left > form.right,
      equalHeight: Math.abs(form.height - rail.height) <= 1.5 && Math.abs(form.bottom - rail.bottom) <= 1.5,
      heightDiff: Math.abs(form.height - rail.height),
      recentVisible: !document.querySelector("#recent-claims").hidden,
      recentAboveStatus: recent.bottom <= status.top + 2,
      emptyHidden: document.querySelector("#status-empty").hidden,
      doneSteps: document.querySelectorAll("#status .claim-step.is-done").length,
    };
  });
  ok("desktop two-column workbench", workbenchLayout.sameRow);
  ok("desktop left/right cards aligned equal height", workbenchLayout.equalHeight, `diff=${workbenchLayout.heightDiff}`);
  ok("recent list visible above status with >=1 record", workbenchLayout.recentVisible && workbenchLayout.recentAboveStatus);
  ok("confirmed hides idle state and completes 4 steps", workbenchLayout.emptyHidden && workbenchLayout.doneSteps === 4);

  // 4c. 1024px / 1023px 临界断点：1024px 双栏同排等高，1023px 切换为领取 → 结果单列
  await page.setViewportSize({ width: 1024, height: 900 });
  await page.waitForTimeout(50);
  const at1024 = await page.evaluate(() => {
    const form = document.querySelector(".claim-card").getBoundingClientRect();
    const rail = document.querySelector(".status-rail").getBoundingClientRect();
    return {
      sameRow: Math.abs(form.top - rail.top) < 2 && rail.left > form.right,
      equalHeight: Math.abs(form.height - rail.height) <= 1.5,
      scrollW: document.documentElement.scrollWidth,
    };
  });
  await page.setViewportSize({ width: 1023, height: 900 });
  await page.waitForTimeout(50);
  const at1023 = await page.evaluate(() => {
    const form = document.querySelector(".claim-card").getBoundingClientRect();
    const rail = document.querySelector(".status-rail").getBoundingClientRect();
    return { stacked: rail.top >= form.bottom - 1, scrollW: document.documentElement.scrollWidth };
  });
  ok("1024px breakpoint keeps equal-height two columns and 1023px stacks without overflow",
    at1024.sameRow && at1024.equalHeight && at1024.scrollW <= 1024 && at1023.stacked && at1023.scrollW <= 1023,
    `1024 sameRow=${at1024.sameRow} eq=${at1024.equalHeight} w=${at1024.scrollW}; 1023 stacked=${at1023.stacked} w=${at1023.scrollW}`);
  await page.setViewportSize({ width: 1100, height: 900 });

  // 5. 切换 Tab 保留地址；?asset=cwbtc 直达
  await page.click("#tab-cwbtc");
  ok("cwbtc tab selected", (await page.locator("#tab-cwbtc").getAttribute("aria-selected")) === "true");
  ok("address kept after switch", (await page.inputValue("#address")) === ADDR);
  ok("fixed amount shown", (await page.locator(".fixed-amount").textContent()).includes("100 cWBTC"));
  ok("URL updated", page.url().includes("asset=cwbtc"));

  // 6. Check both the HTTP result and the localized cooldown.
  const cooldown = page.waitForResponse(res =>
    res.url() === BASE + "/api/claims" && res.request().method() === "POST");
  await page.click("#submit");
  await page.waitForSelector("#error:not([hidden])");
  const errText = await page.locator("#error").textContent();
  ok("429 quota message shown", (await cooldown).status() === 429 && errText.includes("每 10 分钟限领 1 笔 cWBTC"), errText.slice(0, 60));
  const githubLink = page.locator('#error a[href="https://github.com/ckb-devrel/ckb-faucet/issues"]');
  ok("429 shows GitHub issue contact link",
    errText.includes("联系维护团队") && (await page.locator("#error a").count()) === 1
      && (await githubLink.count()) === 1
      && (await githubLink.getAttribute("target")) === "_blank"
      && (await githubLink.getAttribute("rel")) === "noopener");
  await page.locator('[data-lang="en"]:visible').click();
  ok("visible 429 switches to English",
    (await page.locator("#error").textContent()).includes("cWBTC per-address cooldown is 10 minutes.")
      && (await page.locator("#error").textContent()).includes("Contact the maintainers")
      && (await githubLink.isVisible()));
  await page.locator('[data-lang="zh"]:visible').click();
  ok("visible 429 switches back to Chinese",
    (await page.locator("#error").textContent()).includes("每 10 分钟限领 1 笔 cWBTC")
      && (await page.locator("#error").textContent()).includes("联系维护团队")
      && (await githubLink.isVisible()));

  // 7. 键盘操作 Tab：方向键 / End / Home 切换，焦点、aria-selected 与 roving tabindex
  // 一致，地址输入保留，URL 同步更新
  const tabFocusState = () => page.evaluate(() => ({
    active: document.activeElement.id,
    selected: [...document.querySelectorAll('[role="tab"]')]
      .filter((t) => t.getAttribute("aria-selected") === "true").map((t) => t.id),
    tabbable: [...document.querySelectorAll('[role="tab"]')]
      .filter((t) => t.tabIndex === 0).map((t) => t.id),
  }));
  const onSelectedTab = async (id) => {
    const s = await tabFocusState();
    return s.active === id && s.selected.join() === id && s.tabbable.join() === id;
  };

  await page.click("#tab-ckb");
  await page.locator("#tab-ckb").press("ArrowRight");
  ok("arrow key switches tab", await onSelectedTab("tab-cwbtc"));
  await page.locator("#tab-cwbtc").press("ArrowLeft");
  ok("ArrowLeft returns to first tab", await onSelectedTab("tab-ckb"));

  await page.locator("#tab-ckb").press("End");
  ok("End jumps to last tab", await onSelectedTab("tab-cwbtc"));
  ok("End preserves address", (await page.inputValue("#address")) === ADDR);
  ok("End updates URL to cwbtc", page.url().includes("asset=cwbtc"));

  await page.locator("#tab-cwbtc").press("Home");
  ok("Home jumps to first tab", await onSelectedTab("tab-ckb"));
  ok("Home preserves address", (await page.inputValue("#address")) === ADDR);
  ok("Home updates URL to CKB", !page.url().includes("asset="));

  await page.keyboard.press("Tab");
  ok("Tab from selected tab enters address", (await tabFocusState()).active === "address");

  // 8. 刷新恢复：URL hash 指向 CKB 申请
  await page.goto(claimUrl);
  await page.waitForSelector("#status:not([hidden])");
  await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 5000 });
  ok("refresh restores claim", (await page.locator("#status .state").getAttribute("data-state")) === "confirmed");
  ok("address restored", (await page.inputValue("#address")) === ADDR);

  // 9. 同参数再次领取生成新申请，即使本地旧记录还显示 queued。
  const idBefore = (await page.locator("#status h2").textContent()).match(/#(\d+)/)[1];
  ok("confirmed claim offers a new claim", (await page.locator("#submit").textContent()) === "再次领取 10,000 CKB");
  const previousRequest = await (await page.request.get(`${BASE}/api/claims/${idBefore}`)).json();
  await page.evaluate((address) => {
    const storeKey = "faucet.claimPage.v1";
    const store = JSON.parse(localStorage.getItem(storeKey));
    store.apps[`ckb|${address}|10000`].status = "queued";
    localStorage.setItem(storeKey, JSON.stringify(store));
  }, ADDR);
  const repeated = page.waitForResponse((res) =>
    res.url() === `${BASE}/api/claims` && res.request().method() === "POST");
  await page.click("#submit");
  const repeatedResponse = await repeated;
  const nextRequest = repeatedResponse.request().postDataJSON();
  const nextClaim = await repeatedResponse.json();
  ok("new click uses a fresh UUID for the same parameters", nextRequest.request_id !== previousRequest.request_id);
  ok("same parameters create a new claim", repeatedResponse.ok() && nextClaim.deduped === false && String(nextClaim.id) !== idBefore);
  await page.waitForFunction((id) => document.querySelector("#status .state")?.dataset.state === "confirmed"
    && document.querySelector("#status h2")?.textContent.includes(`#${id}`), nextClaim.id, { timeout: 8000 });
  ok("previous claim stays in history", await page.locator(`[data-recent-id="${idBefore}"]`).isVisible());

  // 10. 修改参数 → 新申请
  const prevH2 = await page.locator("#status h2").textContent();
  await page.check('input[name="amount"][value="100000"]');
  await page.click("#submit");
  await page.waitForFunction(
    (prev) => document.querySelector("#status h2")?.textContent !== prev,
    prevH2
  );
  await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 8000 });
  const idNew = (await page.locator("#status h2").textContent()).match(/#(\d+)/)[1];
  ok("changed params new claim", idNew !== idBefore, `new id ${idNew}`);

  // 11. 窄屏 375px：无横向滚动，长哈希不撑破
  await page.setViewportSize({ width: 375, height: 800 });
  await page.goto(claimUrl);
  await page.waitForSelector("#status:not([hidden])");
  const scrollW = await page.evaluate(() => document.documentElement.scrollWidth);
  ok("no horizontal scroll @375", scrollW <= 375, `scrollWidth=${scrollW}`);
  const hashBox = await page.locator(STATUS_HASH).boundingBox();
  ok("hash fits @375", hashBox.width <= 375 - 32);
  await page.screenshot({ path: "/tmp/faucet-narrow.png", fullPage: true });

  // 11a. 平板 768px：领取 → 结果纵向单列堆叠，无横向滚动
  await page.setViewportSize({ width: 768, height: 900 });
  await page.goto(claimUrl);
  await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed");
  const tabletLayout = await page.evaluate(() => {
    const form = document.querySelector(".claim-card").getBoundingClientRect();
    const rail = document.querySelector(".status-rail").getBoundingClientRect();
    return { scrollW: document.documentElement.scrollWidth, stacked: rail.top >= form.bottom - 1 };
  });
  ok("tablet 768px stacks claim above status without overflow", tabletLayout.scrollW <= 768 && tabletLayout.stacked,
    `scrollWidth=${tabletLayout.scrollW}`);
  await page.screenshot({ path: "/tmp/faucet-tablet-768.png", fullPage: true });
  await page.setViewportSize({ width: 375, height: 800 });

  // 11b. 窄屏 320px / 414px 回归：用局部路由响应注入长 Pudge 全地址与 0x 完整
  // 交易哈希（实模式渲染，附区块浏览器链接），不触真实钱包/节点、不写数据库。
  for (const width of [320, 414]) {
    const narrowCtx = await browser.newContext({ viewport: { width, height: 800 } });
    await narrowCtx.grantPermissions(["clipboard-read", "clipboard-write"]);
    const narrowPage = await narrowCtx.newPage();
    await narrowPage.route("**/api/config", (route) => route.fulfill({
      contentType: "application/json",
      body: JSON.stringify({ mode: "pudge-real", network: "ckb_testnet", explorer: "https://testnet.explorer.nervos.org" }),
    }));
    await narrowPage.route("**/api/claims/1", (route) => route.fulfill({
      contentType: "application/json",
      body: JSON.stringify({
        id: 1, asset: "ckb", address: LONG_ADDR, amount: 10000, amount_base: 10000,
        status: "confirmed", batch_status: "confirmed", batch_id: 1,
        tx_hash: FULL_TX_HASH, request_id: `narrow-${width}`, created_at: 1796887042, rejection_reason: null,
      }),
    }));
    await narrowPage.goto(`${BASE}/#claim=1`);
    await narrowPage.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed");
    // 等实模式配置生效并渲染出区块浏览器链接，避免焦点遍历落在异步配置完成之前
    await narrowPage.waitForSelector('#status a.explorer-icon-link[href^="https://testnet.explorer.nervos.org/transaction/"]');

    const addrLoc = narrowPage.locator(STATUS_ADDRESS);
    const hashLoc = narrowPage.locator(STATUS_HASH);
    for (const [button, value] of [[addrLoc, LONG_ADDR], [hashLoc, FULL_TX_HASH]]) {
      const label = button.locator(".inline-copy-text");
      ok("abbreviated label and full accessible value @" + width + " " + value.slice(0, 4),
        await label.isVisible() && await label.textContent() === value.slice(0, 10) + "…" + value.slice(-8)
        && await button.getAttribute("data-copy-value") === value
        && (await button.getAttribute("aria-label")).includes(value));
    }
    ok("explorer uses full hash @" + width,
      await narrowPage.getAttribute("#status a.explorer-icon-link", "href") ===
        "https://testnet.explorer.nervos.org/transaction/" + FULL_TX_HASH);

    // 键盘焦点可见：从资产 Tab 开始用 Tab 顺序遍历表单、复制与浏览器链接
    await narrowPage.locator("#tab-ckb").focus();
    const expectedFocus = ["address", "paste-btn", "amount", "submit", "copy-address", "copy-hash", "explorer"];
    const focusIssues = [];
    const focusSeen = [];
    for (let step = 0; step < expectedFocus.length; step++) {
      await narrowPage.keyboard.press("Tab");
      const f = await narrowPage.evaluate(() => {
        const el = document.activeElement;
        const cs = getComputedStyle(el);
        const r = el.getBoundingClientRect();
        const ow = parseFloat(cs.outlineWidth) || 0;
        const oo = parseFloat(cs.outlineOffset) || 0;
        const ext = ow + Math.max(0, oo);
        return {
          name: el.id || el.getAttribute("name") || (el.dataset.copyValue
            ? (el.dataset.copyValue.startsWith("ckt1") ? "copy-address" : "copy-hash")
            : el.matches("a.explorer-icon-link") ? "explorer" : el.tagName),
          visible: el.matches(":focus-visible") && cs.outlineStyle !== "none" && ow >= 2,
          left: r.left - ext,
          right: r.right + ext,
        };
      });
      focusSeen.push(f.name);
      if (!f.visible) focusIssues.push(`${f.name} outline not visible`);
      if (f.left < 0 || f.right > width) focusIssues.push(`${f.name} outline [${f.left},${f.right}]`);
    }
    const focusOrderOk = focusSeen.every((name, i) => name === expectedFocus[i]);
    if (!focusOrderOk) focusIssues.push(`order=${focusSeen.join(" → ")}`);
    ok(`keyboard focus visible @${width}`, focusIssues.length === 0, focusIssues.join(" | ") || focusSeen.join(" → "));

    await checkCopy(narrowPage, hashLoc, FULL_TX_HASH, "copy full hash @" + width);
    await checkCopy(narrowPage, addrLoc, LONG_ADDR, "copy full address @" + width);
    await narrowPage.mouse.move(0, 0);
    await narrowPage.waitForFunction(() => !document.querySelector(".inline-copy-btn.is-copied"));

    // 无横向溢出：不依赖根容器 overflow-x:clip，逐可见元素核对边界与内容滚动宽
    const overflow = await narrowPage.evaluate((vw) => {
      const bad = [];
      if (document.documentElement.scrollWidth > vw || document.body.scrollWidth > vw) {
        bad.push(`root scrollWidth=${document.documentElement.scrollWidth}`);
      }
      for (const el of document.querySelectorAll(".page *")) {
        if (el.closest("[hidden]")) continue;
        const cs = getComputedStyle(el);
        if (cs.display === "none" || cs.visibility === "hidden") continue;
        const r = el.getBoundingClientRect();
        if (r.width === 0 && r.height === 0) continue;
        const tag = `${el.tagName.toLowerCase()}${el.id ? "#" + el.id : ""}${el.className ? "." + String(el.className).split(" ").join(".") : ""}`;
        if (r.left < -0.5 || r.right > vw + 0.5) bad.push(`${tag} box [${r.left},${r.right}]`);
        // text input 内部横向滚动属正常，其余容器 scrollWidth 不得超过 clientWidth
        if (el.tagName !== "INPUT" && el.clientWidth > 0 && el.scrollWidth > el.clientWidth + 1) {
          bad.push(`${tag} scrollWidth=${el.scrollWidth}>${el.clientWidth}`);
        }
      }
      return bad;
    }, width);
    ok(`no content overflow @${width}`, overflow.length === 0, overflow.join(" | "));
    await narrowPage.screenshot({ path: `/tmp/faucet-narrow-${width}.png`, fullPage: true });
    await narrowCtx.close();
  }

  // 11c. 仅 CKB 实模式（/api/config assets=["ckb"]）：cWBTC Tab 标为未开放、
  // 禁用提交，且键盘聚焦未开放 Tab 后仍能切回 CKB（回归评审 M2 键盘陷阱）。
  {
    const ckbOnlyCtx = await browser.newContext();
    const ckbOnlyPage = await ckbOnlyCtx.newPage();
    let ckbOnlyPosts = 0;
    await ckbOnlyPage.route("**/api/config", (route) => route.fulfill({
      contentType: "application/json",
      body: JSON.stringify({ mode: "pudge-real", network: "ckb_testnet", explorer: "https://testnet.explorer.nervos.org", assets: ["ckb"] }),
    }));
    await ckbOnlyPage.route("**/api/claims", (route) => {
      if (route.request().method() === "POST") ckbOnlyPosts += 1;
      return route.fulfill({ status: 400, contentType: "application/json", body: "{}" });
    });
    await ckbOnlyPage.goto(BASE + "/?asset=cwbtc");
    await ckbOnlyPage.waitForFunction(() => document.querySelector("#tab-cwbtc")?.getAttribute("aria-disabled") === "true");
    await ckbOnlyPage.fill("#address", ADDR);
    ok("ckb-only real mode disables cwbtc submit",
      await ckbOnlyPage.locator("#submit").isDisabled()
        && await ckbOnlyPage.locator("#cwbtc-unavailable").isVisible());
    await ckbOnlyPage.locator("#tab-cwbtc").focus();
    await ckbOnlyPage.keyboard.press("ArrowLeft");
    ok("ckb-only keyboard returns from disabled cwbtc tab to CKB",
      (await ckbOnlyPage.evaluate(() => document.activeElement?.id)) === "tab-ckb"
        && (await ckbOnlyPage.locator("#tab-ckb").getAttribute("aria-selected")) === "true"
        && !(await ckbOnlyPage.locator("#submit").isDisabled()));
    await ckbOnlyPage.keyboard.press("ArrowRight");
    ok("ckb-only keyboard can reach disabled cwbtc tab hint",
      (await ckbOnlyPage.evaluate(() => document.activeElement?.id)) === "tab-cwbtc"
        && await ckbOnlyPage.locator("#submit").isDisabled());
    await ckbOnlyPage.keyboard.press("Home");
    ok("ckb-only Home returns to first enabled tab",
      (await ckbOnlyPage.evaluate(() => document.activeElement?.id)) === "tab-ckb");
    ok("ckb-only unavailable cwbtc never posts", ckbOnlyPosts === 0);
    await ckbOnlyCtx.close();
  }

  // 11d. 终态拒绝（route 注入，不写库）：显示原因与整体失败轨道，不误指具体失败阶段
  {
    const rejCtx = await browser.newContext({ viewport: { width: 1100, height: 900 } });
    const rejPage = await rejCtx.newPage();
    await rejPage.route("**/api/claims/9", (route) => route.fulfill({
      contentType: "application/json",
      body: JSON.stringify({
        id: 9, asset: "ckb", address: ADDR, amount: 10000, amount_base: 10000,
        status: "failed", batch_status: "rejected", batch_id: 1,
        tx_hash: FULL_TX_HASH, request_id: "rejected-9", created_at: 1796887042,
        rejection_reason: "mock definite rejection: input conflict",
      }),
    }));
    await rejPage.goto(`${BASE}/#claim=9`);
    await rejPage.waitForSelector("#status .state[data-state='rejected']");
    const rejView = await rejPage.evaluate(() => ({
      reason: document.querySelector("#status .reason")?.textContent || "",
      failedTrack: document.querySelectorAll("#status .claim-steps.has-failed").length,
      pinnedStep: document.querySelectorAll("#status .claim-step.is-failed").length,
    }));
    ok("rejected claim shows reason and non-pinned failure track",
      rejView.reason.includes("input conflict") && rejView.failedTrack === 1 && rejView.pinnedStep === 0);
    await rejCtx.close();
  }

  // 11e. /api/config 晚于已确认申请返回：先按正式测试网默认文案渲染，配置到达后补齐实模式链接
  {
    const cfgCtx = await browser.newContext({ viewport: { width: 1100, height: 900 } });
    const cfgPage = await cfgCtx.newPage();
    let releaseCfg;
    const cfgGate = new Promise((r) => { releaseCfg = r; });
    await cfgPage.route("**/api/config", async (route) => {
      await cfgGate;
      await route.fulfill({
        contentType: "application/json",
        body: JSON.stringify({ mode: "pudge-real", network: "ckb_testnet", explorer: "https://testnet.explorer.nervos.org", assets: ["ckb", "cwbtc"] }),
      });
    });
    await cfgPage.route("**/api/claims/10", (route) => route.fulfill({
      contentType: "application/json",
      body: JSON.stringify({
        id: 10, asset: "ckb", address: ADDR, amount: 10000, amount_base: 10000,
        status: "confirmed", batch_status: "confirmed", batch_id: 1,
        tx_hash: FULL_TX_HASH, request_id: "late-config-10", created_at: 1796887042, rejection_reason: null,
      }),
    }));
    await cfgPage.goto(`${BASE}/#claim=10`);
    await cfgPage.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed");
    const beforeCfg = await cfgPage.locator("#status .state").textContent();
    ok("late config: claim renders in default Testnet wording first (no mock wording)",
      beforeCfg.trim() === "已上链" && !(await cfgPage.locator("body").textContent()).includes("本地模拟"));
    releaseCfg();
    await cfgPage.waitForSelector('#status a.explorer-icon-link[href^="https://testnet.explorer.nervos.org/transaction/"]');
    ok("late config: confirmed claim re-renders real label and explorer link",
      (await cfgPage.locator("#status .state").textContent()).trim() === "已上链"
        && (await cfgPage.locator("#mode-pill").textContent()).includes("测试网实模式"));
    await cfgCtx.close();
  }

  // 11f. 中英文多语言切换：桌面切换、状态区同步重绘、刷新持久化、?lang=en 深链与 320px 窄屏无溢出
  {
    const i18nCtx = await browser.newContext({ viewport: { width: 1100, height: 900 } });
    const i18nPage = await i18nCtx.newPage();
    await i18nPage.route("**/api/claims/11", (route) => route.fulfill({
      contentType: "application/json",
      body: JSON.stringify({
        id: 11, asset: "ckb", address: ADDR, amount: 10000, amount_base: 10000,
        status: "confirmed", batch_status: "confirmed", batch_id: 1,
        tx_hash: FULL_TX_HASH, request_id: "i18n-11", created_at: 1796887042, rejection_reason: null,
      }),
    }));
    await i18nPage.goto(`${BASE}/#claim=11`);
    await i18nPage.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed");
    await i18nPage.click('.topbar-nav [data-lang="en"]');
    ok("i18n: switch to EN updates html lang, title, h1, CTA, and status",
      (await i18nPage.evaluate(() => document.documentElement.lang)) === "en"
        && (await i18nPage.locator("h1").textContent()) === "CKB Testnet Faucet"
        && (await i18nPage.locator("#submit").textContent()) === "Claim 10,000 CKB"
        && (await i18nPage.locator("#status .state").textContent()).includes("Confirmed"));
    await i18nPage.reload();
    await i18nPage.waitForSelector("#claim-form");
    ok("i18n: EN persists across reload",
      (await i18nPage.evaluate(() => document.documentElement.lang)) === "en"
        && (await i18nPage.locator("h1").textContent()) === "CKB Testnet Faucet");
    await i18nPage.click('.topbar-nav [data-lang="zh"]');
    ok("i18n: switch back to ZH restores Chinese UI",
      (await i18nPage.evaluate(() => document.documentElement.lang)) === "zh-CN"
        && (await i18nPage.locator("h1").textContent()) === "CKB 测试网水龙头");
    await i18nCtx.close();

    // ?lang=en 深链 + 320px 窄屏无横向溢出 + 移动端菜单切换语言
    const enMobileCtx = await browser.newContext({ isMobile: true, hasTouch: true, viewport: { width: 320, height: 800 } });
    const enMobilePage = await enMobileCtx.newPage();
    await enMobilePage.goto(`${BASE}/?lang=en`);
    await enMobilePage.waitForSelector("#claim-form");
    ok("touch devices keep the keyboard closed on load", await enMobilePage.evaluate(() =>
      document.activeElement !== document.querySelector("#address")));
    const mobileHash = enMobilePage.locator("#history .history-tx-btn").first();
    await mobileHash.waitFor({ state: "visible" });
    ok("touch: hash copy is visible without hover and has a 40px target", await mobileHash.evaluate(button =>
      button.getBoundingClientRect().height >= 40
        && Number(getComputedStyle(button.querySelector(".inline-copy-icon")).opacity) > 0));
    ok("touch: readable address field and accessible menu target", await enMobilePage.evaluate(() =>
      parseFloat(getComputedStyle(document.querySelector("#address")).fontSize) >= 16
        && document.querySelector(".mobile-nav-btn").getBoundingClientRect().height >= 40));
    const enScrollW = await enMobilePage.evaluate(() => document.documentElement.scrollWidth);
    ok("i18n: ?lang=en loads English and fits @320 without overflow",
      (await enMobilePage.locator("h1").textContent()) === "CKB Testnet Faucet" && enScrollW <= 320,
      `scrollWidth=${enScrollW}`);
    await enMobilePage.click("#tab-cwbtc");
    ok("i18n: tab switch preserves ?lang=en", enMobilePage.url().includes("lang=en") && enMobilePage.url().includes("asset=cwbtc"));
    await enMobilePage.click(".mobile-nav-btn");
    await enMobilePage.click('.mobile-nav-panel [data-lang="zh"]');
    ok("i18n: mobile menu switches back to ZH",
      (await enMobilePage.locator("h1").textContent()) === "CKB 测试网水龙头");
    await enMobileCtx.close();
  }

  // 11g. 方案 A 归档回归：超过 10 分钟的已上链申请下次访问自动归档到顶部列表、
  // 右侧进入待命态、仅预填地址不切走默认 CKB Tab；点击列表展开详情与收起，保持左右等高
  {
    const archCtx = await browser.newContext({ viewport: { width: 1280, height: 900 } });
    const twoHoursAgo = Math.floor(Date.now() / 1000) - 7200;
    await archCtx.addInitScript(({ addr, ts }) => {
      if (!localStorage.getItem("faucet.claimPage.v1")) {
        localStorage.setItem("faucet.claimPage.v1", JSON.stringify({
          apps: {
            [`ckb|${addr}|10000`]: { requestId: "req-4", claimId: 4, status: "confirmed", batchStatus: "confirmed", createdAt: ts - 3600 },
            [`cwbtc|${addr}|100`]: { requestId: "req-5", claimId: 5, status: "confirmed", batchStatus: "confirmed", createdAt: ts },
          },
        }));
      }
    }, { addr: LONG_ADDR, ts: twoHoursAgo });
    const archPage = await archCtx.newPage();
    await archPage.route("**/api/config", (route) => route.fulfill({
      contentType: "application/json",
      body: JSON.stringify({ mode: "pudge-real", network: "ckb_testnet", explorer: "https://testnet.explorer.nervos.org", assets: ["ckb", "cwbtc"] }),
    }));
    await archPage.route("**/api/claims/5", (route) => route.fulfill({
      contentType: "application/json",
      body: JSON.stringify({
        id: 5, asset: "cwbtc", address: LONG_ADDR, amount: 100, amount_base: 10000000000,
        status: "confirmed", batch_status: "confirmed", batch_id: 5,
        tx_hash: FULL_TX_HASH, request_id: "req-5", created_at: twoHoursAgo, rejection_reason: null,
      }),
    }));
    await archPage.route("**/api/claims/4", (route) => route.fulfill({
      contentType: "application/json",
      body: JSON.stringify({
        id: 4, asset: "ckb", address: LONG_ADDR, amount: 10000, amount_base: 10000,
        status: "failed", batch_status: "rejected", batch_id: 4,
        tx_hash: FULL_TX_HASH, request_id: "req-4", created_at: twoHoursAgo - 3600,
        rejection_reason: "PoolRejectedTransaction: input conflict",
      }),
    }));

    await archPage.goto(`${BASE}/#claim=5`);
    await archPage.waitForSelector("#recent-claims:not([hidden])");
    await archPage.waitForSelector("#status-empty:not([hidden])");
    const archState = await archPage.evaluate(() => {
      const items = [...document.querySelectorAll("#recent-list .recent-item")];
      const form = document.querySelector(".claim-card").getBoundingClientRect();
      const rail = document.querySelector(".status-rail").getBoundingClientRect();
      return {
        statusHidden: document.querySelector("#status").hidden,
        emptyVisible: !document.querySelector("#status-empty").hidden,
        itemCount: items.length,
        railHint: document.querySelector("#rail-hint")?.textContent || "",
        firstHasStatus: items[0]?.textContent.includes("已上链") || false,
        ckbSelected: document.querySelector("#tab-ckb").getAttribute("aria-selected") === "true",
        addrPrefilled: document.querySelector("#address").value,
        hashStripped: !location.hash.includes("claim="),
        formH: form.height,
        railH: rail.height,
        equalHeight: Math.abs(form.height - rail.height) <= 1.5,
      };
    });
    ok("archive: >10m confirmed claim enters standby and pins history at top",
      archState.statusHidden && archState.emptyVisible && archState.itemCount === 2
        && archState.firstHasStatus && archState.hashStripped && archState.railHint.includes("· 2"),
      `hint=${archState.railHint}`);
    ok("archive: keeps default CKB tab while prefilling address",
      archState.ckbSelected && archState.addrPrefilled === LONG_ADDR);
    ok("archive: standby desktop cards equal height", archState.equalHeight);
    await archPage.screenshot({ path: "/tmp/faucet-desktop-archived.png", fullPage: false });

    // 点击顶部 #5 打开详情，标题应为「申请详情 #5」且保持零高度抖动
    await archPage.click('[data-recent-id="5"]');
    await archPage.waitForSelector("#status:not([hidden])");
    await archPage.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed");
    const detailState = await archPage.evaluate(() => {
      const form = document.querySelector(".claim-card").getBoundingClientRect();
      const rail = document.querySelector(".status-rail").getBoundingClientRect();
      const statusEl = document.querySelector("#status");
      return {
        heading: document.querySelector("#status h2")?.textContent || "",
        emptyHidden: document.querySelector("#status-empty").hidden,
        closeVisible: Boolean(document.querySelector("#close-status-btn")),
        formH: form.height,
        railH: rail.height,
        heightDiff: Math.abs(form.height - rail.height),
        noInnerScroll: statusEl.scrollHeight <= statusEl.clientHeight + 1,
      };
    });
    ok("archive: clicking recent item opens detail view",
      detailState.heading.includes("申请详情 #5") && detailState.emptyHidden && detailState.closeVisible);
    ok("archive: detail desktop cards equal height with zero workbench shift",
      detailState.heightDiff <= 1.5 && Math.abs(detailState.formH - archState.formH) <= 1.5 && detailState.noInnerScroll,
      `diff=${detailState.heightDiff} shift=${Math.abs(detailState.formH - archState.formH)} scroll=${detailState.noInnerScroll}`);
    await archPage.screenshot({ path: "/tmp/faucet-desktop-detail.png", fullPage: false });

    // 点击顶部失败记录 #4：不展示误导性区块浏览器链接，且左右卡片仍严格等高
    await archPage.click('[data-recent-id="4"]');
    await archPage.waitForSelector("#status .state[data-state='rejected']");
    const failedState = await archPage.evaluate(() => {
      const form = document.querySelector(".claim-card").getBoundingClientRect();
      const rail = document.querySelector(".status-rail").getBoundingClientRect();
      return {
        explorerCount: document.querySelectorAll("#status a").length,
        hasRetry: Boolean(document.querySelector("#retry-claim-btn")),
        heightDiff: Math.abs(form.height - rail.height),
        shift: Math.abs(form.height - rail.height),
        formH: form.height,
      };
    });
    ok("archive: rejected claim omits misleading explorer link and keeps constant height",
      failedState.explorerCount === 0 && failedState.hasRetry
        && failedState.heightDiff <= 1.5 && Math.abs(failedState.formH - archState.formH) <= 1.5,
      `links=${failedState.explorerCount} formH=${failedState.formH}`);

    // 点击收起按钮回到待命态
    await archPage.click("#close-status-btn");
    await archPage.waitForSelector("#status-empty:not([hidden])");
    ok("archive: collapse button returns to standby and clears hash",
      (await archPage.locator("#status").isHidden()) && !archPage.url().includes("#claim="));
    await archCtx.close();
  }

  // 12. 宽屏截图（?asset=cwbtc 访问无 #claim= 时进入待命态并预填地址）
  await page.setViewportSize({ width: 1100, height: 900 });
  await page.goto(BASE + "/?asset=cwbtc");
  await page.waitForSelector("#claim-form");
  await page.waitForSelector("#status-empty:not([hidden])");
  await page.screenshot({ path: "/tmp/faucet-wide-cwbtc.png", fullPage: true });
  ok("deep link cwbtc tab", (await page.locator("#tab-cwbtc").getAttribute("aria-selected")) === "true");
  ok("deep link cwbtc prefills address and stays in standby",
    (await page.inputValue("#address")) === ADDR && (await page.locator("#status").isHidden()));
  ok("Fiber guide visible on cwbtc deep link", await fiberGuide.isVisible());
  const fiberHref = await page.locator("#amount-cwbtc a").getAttribute("href");
  ok("Fiber guide href unchanged", fiberHref === FIBER_GUIDE_URL, fiberHref || "");

  // 12b. 全局领取历史：mock 模式展示记录且无 explorer 链接、分页加载更多、筛选/空态/失败重试、移动端与桌面布局截图
  {
    const histCtx = await browser.newContext({ viewport: { width: 1280, height: 900 } });
    const histPage = await histCtx.newPage();
    await histPage.goto(BASE + "/");
    await histPage.waitForSelector("#history .history-row");

    const liveHist = await histPage.evaluate(() => {
      const rows = [...document.querySelectorAll("#history .history-row")];
      const links = document.querySelectorAll("#history a").length;
      const hasFullAddress = rows.some((r) => {
        const btn = r.querySelector("[data-copy-address]");
        return btn && btn.dataset.copyValue === btn.dataset.copyAddress
          && btn.dataset.copyValue.startsWith("ckt1") && btn.getAttribute("aria-label").includes(btn.dataset.copyValue);
      });
      return { count: rows.length, links, hasFullAddress };
    });
    ok("history: live mock shows submitted claims with full accessible address and no explorer links",
      liveHist.count >= 1 && liveHist.links === 0 && liveHist.hasFullAddress,
      `count=${liveHist.count} links=${liveHist.links}`);

    // 验证移动端与桌面宽度下：位于 .workbench 之下、#faq 之上且无横向溢出
    for (const width of [320, 375, 414, 768, 1280]) {
      await histPage.setViewportSize({ width, height: 900 });
      await histPage.waitForTimeout(100);
      ok("history hash remains available @" + width, await histPage.locator(".history-tx-btn").first().isVisible());
      const geom = await histPage.evaluate(() => {
        const wb = document.querySelector(".workbench").getBoundingClientRect();
        const hist = document.querySelector("#history").getBoundingClientRect();
        const faq = document.querySelector("#faq").getBoundingClientRect();
        const overflow = document.documentElement.scrollWidth > document.documentElement.clientWidth;
        return {
          belowWorkbench: hist.top >= wb.bottom - 1,
          aboveFaq: hist.bottom <= faq.top + 1,
          overflow,
        };
      });
      ok(`history layout at ${width}px: below workbench, above FAQ, no overflow`,
        geom.belowWorkbench && geom.aboveFaq && !geom.overflow,
        JSON.stringify(geom));
      await histPage.screenshot({ path: `/tmp/faucet-history-${width}.png`, fullPage: true });
    }

    // 模拟多页分页、资产筛选、空状态与失败重试
    await histPage.setViewportSize({ width: 1280, height: 900 });
    const nowSec = Math.floor(Date.now() / 1000);
    const fakeItems = Array.from({ length: 23 }, (_, i) => ({
      id: 100 - i,
      asset: i % 3 === 0 ? "cwbtc" : "ckb",
      address: i % 2 === 0 ? LONG_ADDR : ADDR,
      amount: i % 3 === 0 ? 100 : 10000,
      amount_base: i % 3 === 0 ? 10000000000 : 10000,
      status: "confirmed",
      batch_status: "confirmed",
      tx_hash: FULL_TX_HASH,
      created_at: nowSec - i * 60,
      confirmed_at: nowSec - i * 60 + 30,
    }));
    let failOnce = false;
    await histPage.route("**/api/claims/history*", (route) => {
      const u = new URL(route.request().url());
      const asset = u.searchParams.get("asset");
      const before = u.searchParams.get("before");
      const limit = Math.min(Number(u.searchParams.get("limit") || 20), 50);
      if (failOnce) {
        failOnce = false;
        return route.fulfill({ status: 500, contentType: "application/json", body: JSON.stringify({ error: "internal_error" }) });
      }
      if (asset === "cwbtc") {
        // 模拟空状态
        return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ items: [], next_before: null }) });
      }
      let list = fakeItems;
      if (asset === "ckb") list = list.filter((it) => it.asset === "ckb");
      if (before) list = list.filter((it) => it.id < Number(before));
      const slice = list.slice(0, limit);
      const nextBefore = list.length > limit ? slice[slice.length - 1].id : null;
      return route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ items: slice, next_before: nextBefore }),
      });
    });

    await histPage.goto(BASE + "/");
    await histPage.waitForSelector("#history-more:not([hidden])");
    const page1Count = await histPage.locator("#history .history-row").count();
    ok("history: first page loads 20 rows and shows load-more button", page1Count === 20, `count=${page1Count}`);

    await histPage.click("#history-more");
    await histPage.waitForFunction(() => document.querySelectorAll("#history .history-row").length === 23);
    const moreHiddenAfterLast = await histPage.locator("#history-more").isHidden();
    ok("history: load-more appends remaining rows and hides on last page", moreHiddenAfterLast);

    await histCtx.grantPermissions(["clipboard-read", "clipboard-write"]);
    const firstRow = histPage.locator("#history .history-row").first();
    await checkCopy(histPage, firstRow.locator(".history-address-btn"), LONG_ADDR, "copy history address");
    await checkCopy(histPage, firstRow.locator(".history-tx-btn"), FULL_TX_HASH, "copy history hash");

    // 切到 cWBTC → 空状态
    await histPage.click('[data-history-asset="cwbtc"]');
    await histPage.waitForSelector("#history-empty:not([hidden])");
    ok("history: empty state shown when filter returns 0 items", await histPage.locator("#history-empty").isVisible());

    // 切到 CKB 并触发一次 500 → 展示错误 + 重试恢复
    failOnce = true;
    await histPage.click('[data-history-asset="ckb"]');
    await histPage.waitForSelector("#history-error:not([hidden])");
    ok("history: error box shown on API failure", await histPage.locator("#history-error").isVisible());
    await histPage.click("#history-retry");
    await histPage.waitForSelector("#history .history-row");
    const ckbFilteredCount = await histPage.locator("#history .history-row").count();
    ok("history: retry recovers and renders filtered CKB items", ckbFilteredCount === 15, `count=${ckbFilteredCount}`);

    await histCtx.close();
  }

  // 焦点可见性
  await page.locator("#tab-cwbtc").focus();
  await page.keyboard.press("Tab");
  const outline = await page.evaluate(() => document.activeElement.id === "address" ? getComputedStyle(document.activeElement).outlineStyle : "none");
  ok("focus visible on input", outline !== "none", outline);

  const realErrors = consoleErrors.filter((e) => !e.includes("Failed to load resource"));
  ok("no console errors", realErrors.length === 0, realErrors.join(" | ").slice(0, 120));

  await browser.close();
  console.log(results.join("\n"));
  const fails = results.filter((r) => r.startsWith("FAIL"));
  console.log(fails.length ? `\n${fails.length} FAILURES` : "\nALL PASS");
  process.exit(fails.length ? 1 : 0);
})().catch((e) => { console.error(e); process.exit(2); });
