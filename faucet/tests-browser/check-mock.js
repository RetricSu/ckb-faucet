/* 一键本地 mock 浏览器回归：npm run check:mock
 *
 * 自动构建并启动本地 mock 服务，依次运行 page-check.js（预置一笔 cWBTC
 * 触发 429）与 async-check.js（16 个 CKB mock 输入）。每个套件使用独立
 * 临时 SQLite 数据库和动态空闲端口；无论通过、失败或中断，只停止本脚本
 * 启动的进程并清理自己的临时目录。任一环节失败则以非 0 退出。
 */
const { spawn, spawnSync } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const DIR = __dirname;
const FAUCET_DIR = path.resolve(DIR, "..");
const ARM_BODY = JSON.stringify({
  asset: "cwbtc",
  address: "ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz",
  amount: 100,
  request_id: "arm-cwbtc-cooldown",
});

const children = new Set();
const SUITE_TIMEOUT_MS = Number(process.env.CHECK_MOCK_TIMEOUT_MS) || 240000;
let tmpDir = null;
let cleanedUp = false;
let interrupted = false;

function killTree(child, signal) {
  if (child.exitCode !== null || child.signalCode !== null) return;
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

for (const [sig, code] of [["SIGINT", 130], ["SIGTERM", 143]]) {
  process.on(sig, async () => {
    if (interrupted) {
      cleanup();
      process.exit(code);
    }
    interrupted = true;
    console.error(`\nreceived ${sig}: waiting for child processes to close...`);
    // Forward the signal so Playwright closes Chromium cleanly; SIGKILL on timeout.
    await Promise.all([...children].map((child) => stopChild(child, sig)));
    cleanup();
    process.exit(code);
  });
}
process.on("exit", cleanup);

function run(cmd, args, options = {}, timeoutMs = 0) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, {
      stdio: "inherit",
      detached: process.platform !== "win32",
      windowsHide: true,
      ...options,
    });
    children.add(child);
    let timedOut = false;
    const timer = timeoutMs > 0
      ? setTimeout(() => {
          timedOut = true;
          console.error(`[${path.basename(cmd)} ${args.join(" ")}] timed out after ${timeoutMs} ms`);
          stopChild(child, "SIGTERM");
        }, timeoutMs)
      : null;
    child.on("error", (err) => {
      if (timer) clearTimeout(timer);
      children.delete(child);
      reject(err);
    });
    child.on("exit", (code, signal) => {
      if (timer) clearTimeout(timer);
      children.delete(child);
      resolve(timedOut ? 1 : code === 0 ? 0 : code ?? 128 + (os.constants.signals[signal] || 1));
    });
  });
}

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

function stopChild(child, signal = "SIGTERM") {
  return new Promise((resolve) => {
    if (child.exitCode !== null || child.signalCode !== null) return resolve();
    const timer = setTimeout(() => killTree(child, "SIGKILL"), 3000);
    child.once("exit", () => {
      clearTimeout(timer);
      resolve();
    });
    killTree(child, signal);
  });
}

async function startServer(dbPath, extraArgs) {
  for (let attempt = 1; attempt <= 3; attempt++) {
    const port = await getFreePort();
    const base = `http://127.0.0.1:${port}`;
    const bin = path.join(
      path.resolve(process.env.CARGO_TARGET_DIR || path.join(FAUCET_DIR, "target")),
      "debug",
      process.platform === "win32" ? "faucet.exe" : "faucet"
    );
    const child = spawn(
      bin,
      ["--db", dbPath, "--addr", `127.0.0.1:${port}`, "--sender-poll-ms", "300", "--sender-confirm-ms", "600", ...extraArgs],
      { stdio: ["ignore", "pipe", "pipe"], detached: process.platform !== "win32", windowsHide: true }
    );
    children.add(child);
    let output = "";
    let settled = false;
    const ready = new Promise((resolve, reject) => {
      let done = false;
      const finish = (fn, val) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        fn(val);
      };
      const timer = setTimeout(() => finish(reject, new Error(`server start timed out:\n${output}`)), 15000);
      const onData = (chunk) => {
        output = (output + chunk).slice(-4096);
      };
      child.stdout.on("data", onData);
      child.stderr.on("data", onData);
      child.once("exit", (code) => {
        finish(reject, new Error(`server exited early (code ${code}):\n${output}`));
      });
      child.once("error", (err) => {
        finish(reject, err);
      });
      const pollHealthz = async () => {
        while (!done) {
          try {
            const res = await fetch(`${base}/healthz`);
            if (res.ok) {
              finish(resolve);
              return;
            }
          } catch (_) {
            // server not listening yet
          }
          await new Promise((r) => setTimeout(r, 100));
        }
      };
      pollHealthz();
    });
    try {
      await ready;
      settled = true;
      return { base, stop: () => stopChild(child) };
    } catch (err) {
      if (!settled && child.exitCode === null && child.signalCode === null) {
        await stopChild(child);
      }
      children.delete(child);
      if (attempt === 3 || !/exited early/.test(err.message)) throw err;
    }
  }
}

async function main() {
  const build = spawnSync("cargo", ["build", "--features", "local-mock", "--manifest-path", path.join(FAUCET_DIR, "Cargo.toml")], {
    stdio: "inherit",
  });
  if (build.error) throw build.error;
  if (build.status !== 0) return 1;

  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "faucet-browser-"));
  const suites = [
    { name: "page-check.js", db: path.join(tmpDir, "page.db"), extra: [], arm: true },
    { name: "async-check.js", db: path.join(tmpDir, "async.db"), extra: ["--mock-ckb-inputs", "16"], arm: false },
  ];
  const results = [];
  for (const suite of suites) {
    if (interrupted) break;
    console.log(`\n=== ${suite.name} ===`);
    let server = null;
    let code = 1;
    try {
      server = await startServer(suite.db, suite.extra);
      if (suite.arm) {
        const res = await fetch(`${server.base}/api/claims`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: ARM_BODY,
          signal: AbortSignal.timeout(5000),
        });
        if (!res.ok) throw new Error(`arm cWBTC failed: HTTP ${res.status} ${await res.text()}`);
      }
      code = await run(process.execPath, [path.join(DIR, suite.name)], {
        env: { ...process.env, FAUCET_BASE: server.base },
      }, SUITE_TIMEOUT_MS);
    } catch (err) {
      if (!interrupted) console.error(`[${suite.name}] setup/run error:`, err.message);
    } finally {
      if (server) await server.stop();
    }
    if (interrupted) break;
    results.push({ name: suite.name, code });
    console.log(`=== ${suite.name}: ${code === 0 ? "PASS" : `FAIL (exit ${code})`} ===`);
  }

  console.log("\n=== Summary ===");
  for (const r of results) console.log(`${r.code === 0 ? "PASS" : "FAIL"} ${r.name} (exit ${r.code})`);
  return results.every((r) => r.code === 0) ? 0 : 1;
}

main()
  .then((code) => {
    cleanup();
    process.exitCode = code;
  })
  .catch((err) => {
    console.error(err);
    cleanup();
    process.exitCode = 1;
  });
