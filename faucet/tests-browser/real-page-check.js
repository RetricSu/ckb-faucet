// Real-mode page display assertion for the confirmed Pudge batch hash.
// Read-only: the server runs --no-sender against a COPY of the test DB.
const { chromium } = require("playwright-core");
const fs = require("fs");
const path = require("path");
const os = require("os");

const BASE = process.env.BASE_URL || "http://127.0.0.1:13002";
const CLAIM_ID = process.env.CLAIM_ID || "1";
const TX_HASH =
  process.env.TX_HASH ||
  "0x15be07d7ae3e21ea521963a28a25d7958e9a01478bc36b4c096cfeb094b263e0";
const SHOT = process.env.SHOT || "/tmp/pudge-page.png";

function findChromium() {
  const cache = path.join(os.homedir(), "Library/Caches/ms-playwright");
  const dirs = fs.readdirSync(cache).filter((d) => d.startsWith("chromium-")).sort().reverse();
  for (const d of dirs) {
    for (const rel of [
      "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
      "chrome-mac/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
    ]) {
      const p = path.join(cache, d, rel);
      if (fs.existsSync(p)) return p;
    }
  }
  throw new Error("no cached chromium");
}

(async () => {
  const browser = await chromium.launch({ executablePath: findChromium() });
  const page = await browser.newPage();
  await page.goto(`${BASE}/#claim=${CLAIM_ID}`, { waitUntil: "domcontentloaded" });
  const state = page.locator(".state");
  await state.waitFor({ state: "visible", timeout: 15000 });
  await page.waitForTimeout(500);

  const label = (await state.innerText()).trim();
  const link = page.locator('a[href*="/transaction/"]');
  const href = (await link.getAttribute("href")) || "";
  const txShown = (await page.locator(".hash-row .mono").innerText()).trim();
  const banner = (await page.locator("#mode-banner").innerText()).trim();

  const okLabel = label === "已上链";
  const okLink = href === `https://testnet.explorer.nervos.org/transaction/${TX_HASH}`;
  const okHash = txShown === TX_HASH;
  const okBanner = banner.includes("Pudge 测试网真实发放模式");

  await page.screenshot({ path: SHOT, fullPage: true });
  await browser.close();

  console.log(JSON.stringify({ label, href, txShown, banner: banner.slice(0, 60), okLabel, okLink, okHash, okBanner }, null, 1));
  if (!(okLabel && okLink && okHash && okBanner)) {
    console.error("ASSERTION FAILED");
    process.exit(1);
  }
  console.log("ALL PAGE DISPLAY ASSERTIONS PASSED");
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
