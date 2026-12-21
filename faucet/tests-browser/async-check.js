/* 领取页浏览器验证 — 异步竞态套件
 *
 * 用路由拦截/延迟复现并发场景，覆盖 Manager 要求的异步关联修复：
 *   A. POST 延迟响应期间切 Tab/改地址 → 受理 ID 仍记到提交快照的参数名下，
 *      UI 展示快照申请；URL 更新保留 #claim= 与 ?asset=；刷新恢复后表单
 *      以服务端记录回填。
 *   B. in-flight 防重入：requestSubmit 连续两次只发一次 POST。
 *   C. 存储不可用且 POST 响应丢失时，显式重试沿用原参数与 request_id，
 *      展示 deduped:true 的恢复提示；刷新后退回 URL hash 恢复。
 *   D. 旧 GET 晚于新 GET 返回 → 代际守卫丢弃旧响应，UI 不被覆盖、旧查询
 *      不再安排下一轮。
 *   E. 刷新恢复以“最近实际受理的 ID”为准（hash 指向旧申请时仍恢复最新）。
 *   F. 查询网络失败 → “自动重试中”提示，随后恢复并到达 confirmed。
 *   G. 初始化恢复的首个 GET 被代际约束：预置旧申请 → 刷新 → 拦住恢复
 *      GET → 提交新申请 → 释放旧响应，页面与轮询只跟踪新申请。
 *   H. 慢响应体（headers 已返回、body 解析被延迟）期间 inflight 不释放，
 *      requestSubmit 重入被挡，只发一次 POST。
 *   I. 5xx 保留重试入口，刷新后可恢复。新的领取使用新 UUID，
 *      明确的 400/409/429 拒绝会清除对应的重试入口。
 *
 * 前置条件（全新数据库，不要 arm 冷却；第一笔就是浏览器内 cWBTC 确认。
 * 本套件共消耗 8 个 CKB 模拟输入，需把库存加大到 16）：
 *   rm -f /tmp/faucet-async.db*
 *   cargo run -- --db /tmp/faucet-async.db --addr 127.0.0.1:3210 \
 *     --sender-poll-ms 300 --sender-confirm-ms 600 --mock-ckb-inputs 16
 *
 * 运行：npm i playwright-core && node async-check.js
 * 可用 FAUCET_BASE 覆盖目标地址（默认 http://127.0.0.1:3210）。
 */
const fs = require("fs");
const path = require("path");
const os = require("os");
const { chromium } = require("playwright-core");

const BASE = process.env.FAUCET_BASE || "http://127.0.0.1:3210";
const ADDR = "ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz";
const STORE_KEY = "faucet.claimPage.v1";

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
const delay = (ms) => new Promise((r) => setTimeout(r, ms));
const readStore = (page) =>
  page.evaluate((key) => {
    try { return JSON.parse(localStorage.getItem(key) || "{}"); } catch { return {}; }
  }, STORE_KEY);

(async () => {
  const browser = await chromium.launch({ executablePath: findChromium() });
  const newPage = async () => {
    const ctx = await browser.newContext({ viewport: { width: 1100, height: 900 } });
    const page = await ctx.newPage();
    return { ctx, page };
  };

  /* ---- 0. cWBTC 浏览器侧到达 confirmed（双资产确认补齐） ---- */
  {
    const { page, ctx } = await newPage();
    await page.goto(BASE + "/?asset=cwbtc");
    await page.fill("#address", ADDR);
    await page.click("#submit");
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 8000 });
    const store = await readStore(page);
    ok("cWBTC confirmed in browser",
      store.apps && store.apps[`cwbtc|${ADDR}|100`] && store.apps[`cwbtc|${ADDR}|100`].claimId === 1,
      JSON.stringify(store.apps));
    ok("cwbtc hash copyable", /^[0-9a-f]{64}$/.test(await page.locator(
      '#status [data-copy-value]:not([data-copy-value^="ckt1"])'
    ).getAttribute("data-copy-value")));
    await ctx.close();
  }

  /* ---- A. POST 延迟期间的 Tab/地址改动不影响归属 ---- */
  {
    const { page, ctx } = await newPage();
    let posts = 0;
    await page.route("**/api/claims", async (route) => {
      if (route.request().method() === "POST") {
        posts++;
        await delay(1200); // 模拟慢响应
      }
      const resp = await route.fetch();
      await route.fulfill({ response: resp });
    });
    await page.goto(BASE + "/");
    await page.fill("#address", ADDR);
    await page.check('input[name="amount"][value="10000"]');
    await page.click("#submit");
    // 响应未归：切 Tab、改地址
    await page.click("#tab-cwbtc");
    await page.fill("#address", "ckt1qyq0000replacedwhileinflight0000");
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 10000 });

    const store = await readStore(page);
    const snapKey = `ckb|${ADDR}|10000`;
    const wrongKey = "cwbtc|ckt1qyq0000replacedwhileinflight0000|100";
    ok("A: id recorded under submit snapshot params",
      store.apps && store.apps[snapKey] && store.apps[snapKey].claimId === 2,
      JSON.stringify(store.apps));
    ok("A: no claim id leaked to post-submit params", !store.apps[wrongKey]);
    ok("A: status shows snapshot address", (await page.locator('#status [data-copy-value^="ckt1"]').getAttribute("data-copy-value")) === ADDR);
    ok("A: status shows snapshot asset CKB", (await page.locator("#status .claim-meta-amount").textContent()).includes("CKB"));
    ok("A: url keeps ?asset= and #claim=", page.url() === `${BASE}/?asset=cwbtc#claim=2`, page.url());
    await page.click("#tab-ckb");
    ok("A: tab switch preserves #claim=", page.url() === `${BASE}/#claim=2`, page.url());
    // 刷新恢复：以服务端记录回填
    await page.reload();
    await page.waitForSelector("#status:not([hidden])");
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 5000 });
    ok("A: refresh restores snapshot claim", (await page.locator("#status h2").textContent()).includes("#2"));
    ok("A: refresh refills snapshot address", (await page.inputValue("#address")) === ADDR);
    ok("A: refresh refills snapshot asset", (await page.locator("#tab-ckb").getAttribute("aria-selected")) === "true");
    await ctx.close();
  }

  /* ---- B. in-flight 防重入：两次 requestSubmit 只发一次 POST ---- */
  {
    const { page, ctx } = await newPage();
    let posts = 0;
    await page.route("**/api/claims", async (route) => {
      if (route.request().method() === "POST") {
        posts++;
        await delay(500);
      }
      const resp = await route.fetch();
      await route.fulfill({ response: resp });
    });
    await page.goto(BASE + "/");
    await page.fill("#address", ADDR);
    await page.check('input[name="amount"][value="10000"]');
    await page.waitForSelector("#submit:enabled");
    await page.evaluate(() => {
      document.getElementById("claim-form").requestSubmit();
      document.getElementById("claim-form").requestSubmit(); // 第二次必须被守卫挡下
    });
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 8000 });
    ok("B: in-flight guard sends exactly one POST", posts === 1, `posts=${posts}`);
    ok("B: single claim created", (await page.locator("#status h2").textContent()).includes("#3"));
    await ctx.close();
  }

  /* ---- C. localStorage 不可用时重试仍复用 request_id ---- */
  {
    const ctx = await browser.newContext({ viewport: { width: 1100, height: 900 } });
    await ctx.addInitScript(() => {
      const deny = () => { throw new DOMException("denied", "SecurityError"); };
      Object.defineProperty(Storage.prototype, "getItem", { value: () => null, configurable: true });
      Object.defineProperty(Storage.prototype, "setItem", { value: deny, configurable: true });
    });
    const page = await ctx.newPage();
    const bodies = [];
    await page.route("**/api/claims", async (route) => {
      bodies.push(JSON.parse(route.request().postData()));
      const resp = await route.fetch();
      if (bodies.length === 1) {
        await route.abort();
        return;
      }
      await route.fulfill({ response: resp });
    });
    await page.goto(BASE + "/");
    await page.fill("#address", ADDR);
    await page.check('input[name="amount"][value="10000"]');
    await page.click("#submit");
    await page.waitForSelector("#retry-submission:not([hidden])");
    await page.fill("#address", "ckt1qyq0000replacedwhileinflight0000");
    await page.check('input[name="amount"][value="100000"]');
    await page.click("#retry-submission");
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 8000 });
    ok("C: two POSTs made", bodies.length === 2, `bodies=${bodies.length}`);
    ok("C: retry reuses original parameters and request_id (no storage)",
      bodies.length === 2 && JSON.stringify(bodies[0]) === JSON.stringify(bodies[1]),
      bodies.map((b) => b.request_id).join(" vs "));
    ok("C: retry deduped to same claim", (await page.locator("#status h2").textContent()).includes("#4"));
    ok("C: restored claim is identified", (await page.locator("#status").textContent()).includes("已恢复申请 #4，本次未创建新申请"));
    ok("C: successful retry clears the retry action", !(await page.locator("#retry-submission").isVisible()));
    await page.click("#close-status-btn");
    await page.click('[data-recent-id="4"]');
    ok("C: opening the history item does not repeat the recovery notice",
      !(await page.locator("#status").textContent()).includes("本次未创建新申请"));
    await page.reload(); // 存储不可用 → 退回 URL hash 恢复
    await page.waitForSelector("#status:not([hidden])");
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 5000 });
    ok("C: refresh falls back to hash restore", (await page.locator("#status h2").textContent()).includes("#4"));
    await ctx.close();
  }

  /* ---- D/E. 旧 GET 迟到不覆盖新申请；恢复以最近受理 ID 为准 ---- */
  {
    const { page, ctx } = await newPage();
    let release5;
    const gate5 = new Promise((r) => { release5 = r; });
    let get5 = 0;
    await page.route("**/api/claims/5", async (route) => {
      get5++;
      await gate5; // 扣住旧申请的查询
      const resp = await route.fetch();
      await route.fulfill({ response: resp });
    });
    await page.goto(BASE + "/");
    await page.fill("#address", ADDR);
    await page.check('input[name="amount"][value="10000"]');
    await page.click("#submit"); // 申请 5，GET 被扣住
    await page.waitForSelector("#status:not([hidden])");
    await page.check('input[name="amount"][value="100000"]');
    await page.click("#submit"); // 申请 6，新查询应立即接管 UI
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 8000 });
    ok("D: new claim takes over UI", (await page.locator("#status h2").textContent()).includes("#6"));
    release5(); // 旧申请 5 的迟到响应现在到达
    await delay(1200);
    ok("D: stale response does not overwrite", (await page.locator("#status h2").textContent()).includes("#6"),
      await page.locator("#status h2").textContent());
    ok("D: stale poll not rescheduled", get5 === 1, `GET /5 count=${get5}`);

    // E：hash 指向旧申请 5，刷新恢复仍应选最近受理的 6
    await page.evaluate(() => history.replaceState(null, "", "/#claim=5"));
    await page.reload();
    await page.waitForSelector("#status:not([hidden])");
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 5000 });
    ok("E: refresh restores most recently accepted id", (await page.locator("#status h2").textContent()).includes("#6"),
      await page.locator("#status h2").textContent());
    await ctx.close();
  }

  /* ---- F. 查询网络失败可恢复 ---- */
  {
    const { page, ctx } = await newPage();
    let get7 = 0;
    await page.route("**/api/claims/7", async (route) => {
      get7++;
      if (get7 === 1) return route.abort(); // 第一次查询网络失败
      const resp = await route.fetch();
      await route.fulfill({ response: resp });
    });
    await page.goto(BASE + "/");
    await page.fill("#address", ADDR);
    await page.check('input[name="amount"][value="10000"]');
    await page.click("#submit"); // 申请 7
    await page.waitForFunction(() => document.querySelector("#status").textContent.includes("自动重试"), null, { timeout: 5000 });
    ok("F: network failure shows retry note", true);
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 8000 });
    ok("F: polling recovers to confirmed", true);
    ok("F: retried after failure", get7 >= 2, `GET /7 count=${get7}`);
    await ctx.close();
  }

  /* ---- G. 初始化恢复 GET 晚于新提交返回：不得回填/覆盖/续排 ---- */
  {
    const { page, ctx } = await newPage();
    // 预置旧申请：ckb 10000 → id 8（存储与 hash 都指向它）
    await page.goto(BASE + "/");
    await page.fill("#address", ADDR);
    await page.check('input[name="amount"][value="10000"]');
    await page.click("#submit");
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 8000 });
    ok("G: old claim accepted", (await page.locator("#status h2").textContent()).includes("#8"));

    // 刷新：初始化恢复的首个 GET /8 被扣住
    let release8;
    const gate8 = new Promise((r) => { release8 = r; });
    let get8 = 0;
    await page.route("**/api/claims/8", async (route) => {
      get8++;
      await gate8;
      const resp = await route.fetch();
      await route.fulfill({ response: resp });
    });
    await page.reload();
    await page.waitForFunction(() => true); // 让路由先注册
    await page.waitForTimeout(300);
    ok("G: init restore GET held", get8 >= 1, `GET /8 count=${get8}`);

    // 恢复被扣住期间提交新申请（100000 → id 9）
    await page.fill("#address", ADDR); // 回填被扣住，地址需先补上
    await page.check('input[name="amount"][value="100000"]');
    await page.click("#submit");
    await page.waitForFunction(
      () => document.querySelector("#status .state")?.dataset.state === "confirmed"
        && document.querySelector("#status h2").textContent.includes("#9"),
      null, { timeout: 8000 }
    );
    ok("G: new claim takes over while restore in flight", true);

    release8(); // 旧恢复响应迟到到达
    await delay(1200);
    ok("G: stale restore does not overwrite UI",
      (await page.locator("#status h2").textContent()).includes("#9"),
      await page.locator("#status h2").textContent());
    ok("G: stale restore does not backfill form",
      (await page.locator('input[name="amount"]:checked').inputValue()) === "100000");
    ok("G: stale restore not rescheduled", get8 === 1, `GET /8 count=${get8}`);
    await ctx.close();
  }

  /* ---- H. 慢响应体（headers 已返回、body 未读完）期间不可重入 ---- */
  {
    const ctx = await browser.newContext({ viewport: { width: 1100, height: 900 } });
    // 延迟 POST 的 body 解析 800ms：fetch promise 在 headers 到达时即解决，
    // 旧实现在此已解除 inflight，窗口内第二次提交会真的发出 POST。
    await ctx.addInitScript(() => {
      const orig = window.fetch.bind(window);
      window.fetch = async (...args) => {
        const res = await orig(...args);
        const isPostClaims =
          typeof args[0] === "string" && args[0].endsWith("/api/claims") &&
          args[1] && args[1].method === "POST";
        if (isPostClaims) {
          const origJson = res.json.bind(res);
          res.json = async () => {
            await new Promise((r) => setTimeout(r, 800));
            return origJson();
          };
        }
        return res;
      };
    });
    const page = await ctx.newPage();
    let posts = 0;
    await page.route("**/api/claims", async (route) => {
      if (route.request().method() === "POST") posts++;
      const resp = await route.fetch();
      await route.fulfill({ response: resp });
    });
    await page.goto(BASE + "/");
    await page.fill("#address", ADDR);
    await page.check('input[name="amount"][value="10000"]');
    await page.click("#submit");
    await delay(250); // 已进入 body 解析窗口（fetch 已解决、json 被扣 800ms）
    await page.evaluate(() => document.getElementById("claim-form").requestSubmit());
    await page.waitForFunction(() => document.querySelector("#status .state")?.dataset.state === "confirmed", null, { timeout: 10000 });
    ok("H: slow body cannot re-enter submit", posts === 1, `posts=${posts}`);
    ok("H: single claim tracked", (await page.locator("#status h2").textContent()).includes("#10"));
    await ctx.close();
  }

  /* ---- I. 刷新恢复待重试项与 HTTP 失败分类 ---- */
  {
    const { page, ctx } = await newPage();
    const bodies = [];
    const statuses = [503, 429, 429, 400, 409];
    await page.route("**/api/claims", async (route) => {
      const status = statuses[bodies.length];
      bodies.push(route.request().postDataJSON());
      await route.fulfill({ status, json: { detail: "test rejection" } });
    });
    await page.goto(BASE + "/");
    await page.fill("#address", ADDR);
    const retry = page.locator("#retry-submission");
    const messages = {
      503: "服务暂时不可用，请稍后再试。",
      429: "test rejection.因项目测试需要更多 CKB 或更高额度？可联系维护团队申请：提交 GitHub Issue ↗",
      400: "请求无效：test rejection。",
      409: "申请与之前记录冲突：test rejection。修改地址或数量后可重新提交。",
    };
    const clickAndWaitForError = async (selector, status) => {
      const response = page.waitForResponse(res =>
        res.url() === BASE + "/api/claims" && res.request().method() === "POST");
      await page.click(selector);
      ok("I: expected rejection " + status, (await response).status() === status);
      await page.waitForFunction(message => {
        const error = document.querySelector("#error");
        return !error.hidden && error.textContent.trim() === message && !document.querySelector("#submit").disabled;
      }, messages[status]);
    };
    await clickAndWaitForError("#submit", 503);
    ok("I: 5xx preserves the retry action", await retry.isVisible());
    await page.reload();
    await retry.waitFor({ state: "visible" });
    await page.fill("#address", ADDR);
    await clickAndWaitForError("#submit", 429);
    ok("I: a new claim after uncertain submission gets a fresh UUID",
      bodies[0].request_id !== bodies[1].request_id);
    await clickAndWaitForError("#retry-submission", 429);
    ok("I: retry after reload reuses the uncertain submission payload",
      JSON.stringify(bodies[0]) === JSON.stringify(bodies[2]));
    ok("I: definitive 429 clears the retry action", !(await retry.isVisible()));
    for (const status of [400, 409]) {
      await clickAndWaitForError("#submit", status);
      ok(`I: definitive ${status} clears the retry action`, !(await retry.isVisible()));
    }
    await ctx.close();
  }

  await browser.close();
  console.log(results.join("\n"));
  const fails = results.filter((r) => r.startsWith("FAIL"));
  console.log(fails.length ? `\n${fails.length} FAILURES` : "\nALL PASS");
  process.exit(fails.length ? 1 : 0);
})().catch((e) => { console.error(e); process.exit(2); });
