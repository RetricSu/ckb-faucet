/* 正式实模式浏览器回归：npm run check:real
 *
 * 启动默认（real-only）faucet 二进制 + loopback pudge_stub（合成 0600 密钥 +
 * 临时 SQLite），在无头 Chromium 中核对正式页面：CKB 测试网标识、无「本地模拟」
 * 文案、CKB 与 cWBTC 真实组批确认 + 区块浏览器链接，以及 /api/config 失败时
 * 禁用提交且不回退为 mock 文案。结束（含失败/中断）自动清理子进程与临时目录。
 */
const { spawn, spawnSync } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");
const { chromium } = require("playwright-core");

const DIR = __dirname;
const FAUCET_DIR = path.resolve(DIR, "..");
const BIN = path.join(
  path.resolve(process.env.CARGO_TARGET_DIR || path.join(FAUCET_DIR, "target")),
  "debug",
  process.platform === "win32" ? "faucet.exe" : "faucet"
);
const STUB_BIN = path.join(path.dirname(BIN), "examples", process.platform === "win32" ? "pudge_stub.exe" : "pudge_stub");
const ADDR = "ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz";

const children = new Set();
let tmpDir = null;
let cleanedUp = false;

function killTree(child, signal) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  try {
    if (process.platform !== "win32") process.kill(-child.pid, signal);
    else child.kill(signal);
  } catch {
    try { child.kill(signal); } catch { /* already gone */ }
  }
}

function cleanup() {
  if (cleanedUp) return;
  cleanedUp = true;
  for (const child of children) killTree(child, "SIGKILL");
  if (tmpDir) fs.rmSync(tmpDir, { recursive: true, force: true });
}
for (const sig of ["SIGINT", "SIGTERM"]) {
  process.on(sig, () => { cleanup(); process.exit(1); });
}
process.on("exit", cleanup);

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const { port } = srv.address();
      srv.close((err) => (err ? reject(err) : resolve(port)));
    });
  });
}

function run(cmd, args) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, { stdio: ["ignore", "pipe", "pipe"], detached: process.platform !== "win32" });
    children.add(child);
    let output = "";
    const onData = (c) => { output += c; };
    child.stdout.on("data", onData);
    child.stderr.on("data", onData);
    child.once("error", reject);
    child.once("exit", (code) => {
      children.delete(child);
      if (code === 0) resolve(output);
      else reject(new Error(`${path.basename(cmd)} exited ${code}:\n${output}`));
    });
  });
}

async function waitHttp(url, proc) {
  for (let i = 0; i < 60; i++) {
    if (proc.exitCode !== null) throw new Error(`process exited early (${proc.exitCode})`);
    try {
      const res = await fetch(url, { signal: AbortSignal.timeout(1000) });
      if (res.ok) return;
    } catch { /* retry */ }
    await new Promise((r) => setTimeout(r, 250));
  }
  throw new Error(`timed out waiting for ${url}`);
}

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
  if (!cond) console.error(`FAIL: ${name} ${extra}`);
};

async function claimAndConfirm(page, asset, expectedAmount) {
  await page.click("#tab-" + asset);
  await page.fill("#address", ADDR);
  const submitted = page.waitForResponse(res =>
    res.request().method() === "POST" && new URL(res.url()).pathname === "/api/claims");
  await page.click("#submit");
  const response = await submitted;
  if (!response.ok()) throw new Error(asset + " claim failed: " + response.status());
  const { id } = await response.json();
  await page.waitForFunction(claimId =>
    document.querySelector("#status .state")?.dataset.state === "confirmed"
      && document.querySelector("#status h2 .mono")?.textContent === "#" + claimId,
    id, { timeout: 15000 });
  const status = page.locator("#status");
  const hash = await status.locator('[data-copy-value^="0x"]').getAttribute("data-copy-value");
  const href = await status.locator("a.explorer-icon-link").getAttribute("href");
  ok(asset + " confirmed with the expected amount",
    (await status.locator(".state").innerText()).trim() === "已上链"
      && await status.locator(".claim-meta-amount strong").innerText() === expectedAmount);
  ok(asset + " explorer link matches the full hash", /^0x[0-9a-f]{64}$/.test(hash)
    && href === "https://testnet.explorer.nervos.org/transaction/" + hash, href);
  ok(asset + " confirmed view has no mock wording", !(await page.locator("body").innerText()).includes("本地模拟"));
}

async function main() {
  for (const [cmd, args] of [
    ["cargo", ["build", "--offline", "--locked", "--manifest-path", path.join(FAUCET_DIR, "Cargo.toml"), "--bin", "faucet"]],
    ["cargo", ["build", "--offline", "--locked", "--features", "local-mock", "--manifest-path", path.join(FAUCET_DIR, "Cargo.toml"), "--example", "pudge_stub"]],
  ]) {
    const code = await new Promise((resolve) => {
      const p = spawn(cmd, args, { stdio: "inherit" });
      p.once("exit", (c) => resolve(c));
    });
    if (code !== 0) return 1;
  }

  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "faucet-real-browser-"));
  const keysOut = await run(STUB_BIN, ["--gen-synthetic-keys", path.join(tmpDir, "keys")]);
  const [ckbAddr, cwbtcAddr] = keysOut.trim().split("\n");
  const stubPort = await getFreePort();
  const faucetPort = await getFreePort();
  const stubUrl = `http://127.0.0.1:${stubPort}`;
  const base = `http://127.0.0.1:${faucetPort}`;

  const stub = spawn(STUB_BIN, ["--addr", `127.0.0.1:${stubPort}`, "--ckb-address", ckbAddr, "--cwbtc-address", cwbtcAddr], {
    stdio: "ignore", detached: process.platform !== "win32",
  });
  children.add(stub);
  await waitHttp(`${stubUrl}/__stats`, stub);

  const server = spawn(BIN, [
    "--real-ckb", "--real-cwbtc",
    "--db", path.join(tmpDir, "real.db"),
    "--addr", `127.0.0.1:${faucetPort}`,
    "--pudge-secrets", path.join(tmpDir, "keys", "ckb-hot.json"),
    "--pudge-cwbtc-secrets", path.join(tmpDir, "keys", "cwbtc-hot.json"),
    "--pudge-rpc", stubUrl, "--pudge-indexer", stubUrl,
    "--sender-poll-ms", "200",
  ], { stdio: "ignore", detached: process.platform !== "win32" });
  children.add(server);
  await waitHttp(`${base}/healthz`, server);

  const browser = await chromium.launch({ executablePath: findChromium() });
  try {
    const page = await browser.newPage();
    await page.goto(base + "/");
    await page.waitForSelector("#mode-banner[hidden]", { state: "attached" });
    ok("real mode shows CKB Testnet", await page.locator("#mode-pill .mode-label").innerText() === "CKB 测试网"
      && (await page.locator("#mode-sr").textContent()).includes("测试网实模式"));
    ok("no mock wording on initial real page", !(await page.locator("body").innerText()).includes("本地模拟"));
    ok("empty address disables submit", await page.locator("#submit").isDisabled());
    await claimAndConfirm(page, "ckb", "10,000 CKB");
    await claimAndConfirm(page, "cwbtc", "100 cWBTC");

    // Fail-closed check: /api/config unreachable -> submit disabled, no mock fallback.
    const failCtx = await browser.newContext();
    const failPage = await failCtx.newPage();
    await failPage.route("**/api/config", (route) => route.abort());
    await failPage.goto(base + "/");
    await failPage.waitForSelector("#mode-banner.is-error");
    await failPage.fill("#address", ADDR);
    ok("config failure disables submit with a valid address", await failPage.locator("#submit").isDisabled());
    ok("config failure shows no mock wording", !(await failPage.locator("body").textContent()).includes("本地模拟"));
    await failCtx.close();
  } finally {
    await browser.close();
  }

  console.log("\n=== Real-mode browser summary ===");
  for (const r of results) console.log(r);
  return results.every((r) => r.startsWith("PASS")) ? 0 : 1;
}

main()
  .then((code) => { cleanup(); process.exitCode = code; })
  .catch((err) => { console.error(err); cleanup(); process.exitCode = 1; });
