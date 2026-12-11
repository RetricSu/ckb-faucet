/* 领取页浏览器验证 — 基础行为套件（31 项断言）
 *
 * 覆盖：页面加载、默认 CKB Tab、?asset=cwbtc 深链、双资产金额展示、客户端
 * 基本检查、CKB 提交到 mock confirmed、模拟哈希可复制且无链上链接、429 展示、
 * Tab 键盘操作、切换保留地址、URL 更新、刷新经 hash 恢复、同参数复用申请 ID、
 * 改参数开新申请、窄屏 375px 无横向滚动、焦点可见。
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
const FIBER_GUIDE_URL = "https://www.fiber.world/docs/build/cwbtc-payment";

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
  await page.waitForSelector("#claim-form");
  ok("index loads", await page.locator("h1").textContent() === "CKB 测试网水龙头");
  ok("default CKB tab", (await page.locator("#tab-ckb").getAttribute("aria-selected")) === "true");
  ok("ckb amounts visible", await page.locator("#amount-ckb").isVisible());
  ok("cwbtc amounts hidden", !(await page.locator("#amount-cwbtc").isVisible()));
  ok("Fiber guide hidden on CKB tab", !(await fiberGuide.isVisible()));
  ok("mock banner visible", await page.locator(".mock-banner").isVisible());

  // 2. 客户端基本检查：空地址、非法地址
  await page.click("#submit");
  ok("empty address blocked", await page.locator("#error").isVisible());
  ok("empty address msg", (await page.locator("#error").textContent()).includes("请输入"));
  await page.fill("#address", "ckb1qqqqbad");
  await page.click("#submit");
  ok("mainnet prefix blocked client-side", (await page.locator("#error").textContent()).includes("ckt1"));

  // 3. CKB 完整流程：提交 → queued → confirmed
  await page.fill("#address", ADDR);
  await page.check('input[name="amount"][value="10000"]');
  await page.click("#submit");
  await page.waitForSelector("#status:not([hidden])");
  await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 8000 });
  const claimUrl = page.url();
  const ckbState = await page.locator("#status .state").getAttribute("data-state");
  const ckbHash = (await page.locator(".hash-row .mono").textContent()).trim();
  ok("CKB reaches confirmed", ckbState === "confirmed", claimUrl);
  ok("mock hash shown", /^[0-9a-f]{64}$/.test(ckbHash));
  ok("no chain/explorer link", (await page.locator("#status a").count()) === 0);
  ok("hash label notes local mock", (await page.locator("#status .hint").last().textContent()).includes("本地模拟"));

  // 4. 复制按钮
  await ctx.grantPermissions(["clipboard-read", "clipboard-write"]);
  await page.click("[data-copy]");
  await page.waitForTimeout(300);
  const clip = await page.evaluate(() => navigator.clipboard.readText());
  ok("copy hash to clipboard", clip === ckbHash);

  // 5. 切换 Tab 保留地址；?asset=cwbtc 直达
  await page.click("#tab-cwbtc");
  ok("cwbtc tab selected", (await page.locator("#tab-cwbtc").getAttribute("aria-selected")) === "true");
  ok("address kept after switch", (await page.inputValue("#address")) === ADDR);
  ok("fixed amount shown", (await page.locator(".fixed-amount").textContent()).includes("100 cWBTC"));
  ok("URL updated", page.url().includes("asset=cwbtc"));

  // 6. cWBTC 提交（已 arm 冷却）→ 429 展示
  await page.click("#submit");
  await page.waitForSelector("#error:not([hidden])");
  const errText = await page.locator("#error").textContent();
  ok("429 quota message shown", errText.includes("429"), errText.slice(0, 60));

  // 7. 键盘操作 Tab：聚焦 CKB tab，ArrowRight 切到 cWBTC
  await page.click("#tab-ckb", { force: true });
  await page.locator("#tab-ckb").press("ArrowRight");
  ok("arrow key switches tab", (await page.locator("#tab-cwbtc").getAttribute("aria-selected")) === "true");

  // 8. 刷新恢复：URL hash 指向 CKB 申请
  await page.goto(claimUrl);
  await page.waitForSelector("#status:not([hidden])");
  await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 5000 });
  ok("refresh restores claim", (await page.locator("#status .state").getAttribute("data-state")) === "confirmed");
  ok("address restored", (await page.inputValue("#address")) === ADDR);

  // 9. 幂等：相同参数再点提交 → 复用同一 ID
  const idBefore = (await page.locator("#status h2").textContent()).match(/#(\d+)/)[1];
  await page.click("#submit");
  await page.waitForSelector("#status .state");
  const idAfter = (await page.locator("#status h2").textContent()).match(/#(\d+)/)[1];
  ok("same params reuses claim id", idBefore === idAfter, `id ${idBefore}`);

  // 10. 修改参数 → 新申请
  const prevH2 = `申请 #${idBefore}`;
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
  const hashBox = await page.locator(".hash-row .mono").boundingBox();
  ok("hash fits @375", hashBox.width <= 375 - 32);
  await page.screenshot({ path: "/tmp/faucet-narrow.png", fullPage: true });

  // 12. 宽屏截图（?asset=cwbtc 深链不被恢复逻辑覆盖）
  await page.setViewportSize({ width: 1100, height: 900 });
  await page.goto(BASE + "/?asset=cwbtc");
  await page.waitForSelector("#claim-form");
  await page.screenshot({ path: "/tmp/faucet-wide-cwbtc.png", fullPage: true });
  ok("deep link cwbtc tab", (await page.locator("#tab-cwbtc").getAttribute("aria-selected")) === "true");
  ok("Fiber guide visible on cwbtc deep link", await fiberGuide.isVisible());
  const fiberHref = await page.locator("#amount-cwbtc a").getAttribute("href");
  ok("Fiber guide href unchanged", fiberHref === FIBER_GUIDE_URL, fiberHref || "");

  // 焦点可见性
  await page.locator("#address").focus();
  const outline = await page.evaluate(() => getComputedStyle(document.activeElement).outlineStyle);
  ok("focus visible on input", outline !== "none", outline);

  const realErrors = consoleErrors.filter((e) => !e.includes("Failed to load resource"));
  ok("no console errors", realErrors.length === 0, realErrors.join(" | ").slice(0, 120));

  await browser.close();
  console.log(results.join("\n"));
  const fails = results.filter((r) => r.startsWith("FAIL"));
  console.log(fails.length ? `\n${fails.length} FAILURES` : "\nALL PASS");
  process.exit(fails.length ? 1 : 0);
})().catch((e) => { console.error(e); process.exit(2); });
