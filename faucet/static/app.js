/* CKB 测试网水龙头 · 本地领取页
 *
 * 同源调用 POST /api/claims 与 GET /api/claims/{id}（faucet/README.md）。
 * 浏览器只做基本输入检查，地址/额度以服务端校验为准。
 *
 * 幂等语义：同一逻辑申请 = 资产 + 地址 + 金额。相同参数的连续点击、
 * 网络未知或重试复用同一个 request_id（服务端按 request_id 去重，不
 * 重复占额度）；修改任一参数才生成新的 request_id，开启新申请。
 */
(() => {
  "use strict";

  const POLL_MS = 1500;
  const STORE_KEY = "faucet.claimPage.v1";
  const MAX_TRACKED_APPS = 8; // 每个逻辑申请一条记录（参数 → request_id/claim_id）

  // 与 faucet/src/lib.rs 的状态机一致；rejected 来自 batch_status。
  const STATUS_LABELS = {
    queued: "等待组批",
    batched: "已组批",
    broadcast: "已广播",
    confirmed: "已上链（本地模拟）",
    failed: "发放失败",
  };
  const TERMINAL = new Set(["confirmed", "failed"]);

  const $ = (sel) => document.querySelector(sel);
  const tabs = [...document.querySelectorAll('[role="tab"]')];
  const panel = $("#claim-panel");
  const form = $("#claim-form");
  const addressInput = $("#address");
  const amountCkb = $("#amount-ckb");
  const amountCwbtc = $("#amount-cwbtc");
  const submitBtn = $("#submit");
  const errorBox = $("#error");
  const statusBox = $("#status");

  let currentAsset = "ckb";
  let pollTimer = null;

  /* ---------- storage ---------- */

  function readStore() {
    try {
      const raw = localStorage.getItem(STORE_KEY);
      const parsed = raw ? JSON.parse(raw) : null;
      if (parsed && parsed.apps && typeof parsed.apps === "object") return parsed;
    } catch {
      /* fallthrough */
    }
    return { apps: {} };
  }

  function writeStore(patch) {
    try {
      const next = Object.assign({}, readStore(), patch);
      localStorage.setItem(STORE_KEY, JSON.stringify(next));
    } catch {
      /* 存储不可用时页面功能不受影响 */
    }
  }

  /* ---------- request_id ---------- */

  // 逻辑申请的键：资产 + 地址 + 金额。相同键复用原 request_id（服务端按
  // request_id 幂等去重，不重复占额度）；键变化才生成新 ID 开启新申请。
  function appKey(p) {
    return `${p.asset}|${p.address}|${p.amount}`;
  }

  function findAppByClaimId(id) {
    const apps = readStore().apps;
    const keys = Object.keys(apps);
    for (let i = keys.length - 1; i >= 0; i--) {
      if (apps[keys[i]].claimId === id) return keys[i];
    }
    return null;
  }

  function uuid() {
    if (crypto.randomUUID) return crypto.randomUUID();
    const buf = new Uint8Array(16);
    crypto.getRandomValues(buf);
    buf[6] = (buf[6] & 0x0f) | 0x40;
    buf[8] = (buf[8] & 0x3f) | 0x80;
    const h = [...buf].map((b) => b.toString(16).padStart(2, "0")).join("");
    return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
  }

  function currentParams() {
    const amount =
      currentAsset === "ckb"
        ? Number(form.querySelector('input[name="amount"]:checked').value)
        : 100;
    return { asset: currentAsset, address: addressInput.value.trim(), amount };
  }

  // 同一逻辑申请复用原 request_id；修改任一参数才换新 ID 并开启新申请。
  // 各逻辑申请并存（如先 CKB 再 cWBTC 再回 CKB），互不覆盖。
  function requestIdForCurrent() {
    const key = appKey(currentParams());
    const apps = readStore().apps;
    if (apps[key] && apps[key].requestId) {
      return apps[key].requestId;
    }
    const requestId = uuid();
    const next = Object.assign({}, apps);
    const keys = Object.keys(next);
    if (keys.length >= MAX_TRACKED_APPS) delete next[keys[0]];
    next[key] = { requestId, claimId: null };
    writeStore({ apps: next });
    return requestId;
  }

  // 受理成功：把申请 ID 记到对应逻辑申请名下，供刷新后恢复查询。
  function recordClaimId(params, claimId) {
    const apps = Object.assign({}, readStore().apps);
    const key = appKey(params);
    const prev = apps[key] || {};
    apps[key] = Object.assign({}, prev, { claimId });
    writeStore({ apps });
  }

  /* ---------- tabs ---------- */

  function setAsset(asset, updateUrl) {
    currentAsset = asset;
    for (const tab of tabs) {
      const selected = tab.dataset.asset === asset;
      tab.setAttribute("aria-selected", String(selected));
      tab.tabIndex = selected ? 0 : -1;
    }
    panel.setAttribute("aria-labelledby", `tab-${asset}`);
    amountCkb.hidden = asset !== "ckb";
    amountCwbtc.hidden = asset !== "cwbtc";
    if (updateUrl) {
      const url = asset === "ckb" ? "/" : "/?asset=cwbtc";
      history.replaceState(null, "", url);
    }
  }

  tabs.forEach((tab, i) => {
    tab.addEventListener("click", () => setAsset(tab.dataset.asset, true));
    tab.addEventListener("keydown", (e) => {
      let next = null;
      if (e.key === "ArrowRight") next = (i + 1) % tabs.length;
      else if (e.key === "ArrowLeft") next = (i - 1 + tabs.length) % tabs.length;
      else if (e.key === "Home") next = 0;
      else if (e.key === "End") next = tabs.length - 1;
      if (next !== null) {
        e.preventDefault();
        tabs[next].focus();
        setAsset(tabs[next].dataset.asset, true);
      }
    });
  });

  /* ---------- errors ---------- */

  function showError(message) {
    errorBox.textContent = message;
    errorBox.hidden = false;
  }

  function clearError() {
    errorBox.hidden = true;
    errorBox.textContent = "";
  }

  /* ---------- status rendering ---------- */

  function escapeHtml(s) {
    return s.replace(/[&<>"']/g, (c) => ({
      "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
    }[c]));
  }

  function setBusy(busy) {
    submitBtn.disabled = busy;
    submitBtn.textContent = busy ? "提交中…" : "领取";
  }

  function renderClaim(data, extraNote) {
    const rejected = data.batch_status === "rejected";
    const stateKey = rejected ? "rejected" : data.status;
    const label = rejected
      ? STATUS_LABELS.failed
      : STATUS_LABELS[data.status] || data.status;

    const assetLabel = data.asset === "ckb" ? "CKB" : "cWBTC";
    let html = `<h2>申请 #${data.id}</h2><dl>`;
    html += `<dt>资产</dt><dd>${assetLabel}</dd>`;
    html += `<dt>金额</dt><dd>${Number(data.amount).toLocaleString("en-US")} ${assetLabel}</dd>`;
    html += `<dt>收款地址</dt><dd class="mono">${escapeHtml(data.address)}</dd>`;
    html += `<dt>状态</dt><dd><span class="state" data-state="${escapeHtml(stateKey)}">${escapeHtml(label)}</span></dd>`;
    if (data.tx_hash) {
      html += `<dt>交易哈希</dt><dd><div class="hash-row">` +
        `<span class="mono">${escapeHtml(data.tx_hash)}</span>` +
        `<button type="button" class="secondary" data-copy="${escapeHtml(data.tx_hash)}">复制</button>` +
        `</div><p class="hint">本地模拟哈希，仅可复制核对，无链上链接。</p></dd>`;
    }
    if (rejected && data.rejection_reason) {
      html += `<dt>原因</dt><dd class="reason">${escapeHtml(data.rejection_reason)}</dd>`;
    }
    html += "</dl>";
    if (extraNote) html += `<p class="hint">${escapeHtml(extraNote)}</p>`;
    statusBox.innerHTML = html;
    statusBox.hidden = false;

    const copyBtn = statusBox.querySelector("[data-copy]");
    if (copyBtn) {
      copyBtn.addEventListener("click", async () => {
        const text = copyBtn.dataset.copy;
        try {
          await navigator.clipboard.writeText(text);
          copyBtn.textContent = "已复制";
        } catch {
          // 剪贴板不可用时退化为选中文本提示
          copyBtn.textContent = "复制失败";
        }
        setTimeout(() => { copyBtn.textContent = "复制"; }, 1500);
      });
    }
  }

  /* ---------- polling ---------- */

  function stopPolling() {
    if (pollTimer !== null) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
  }

  function schedulePoll(id) {
    stopPolling();
    pollTimer = setTimeout(() => poll(id), POLL_MS);
  }

  async function poll(id) {
    pollTimer = null;
    let res;
    try {
      res = await fetch(`/api/claims/${id}`, { headers: { accept: "application/json" } });
    } catch {
      renderClaimNote(id, "网络暂时不可用，自动重试中…");
      schedulePoll(id);
      return;
    }
    if (res.status === 404) {
      renderClaimNote(id, "未找到该申请，可能来自另一个数据库文件。");
      return;
    }
    if (!res.ok) {
      renderClaimNote(id, `查询暂时失败（HTTP ${res.status}），自动重试中…`);
      schedulePoll(id);
      return;
    }
    const data = await res.json();
    renderClaim(data);
    if (data.batch_status === "rejected" || TERMINAL.has(data.status)) {
      return; // 终态：停止轮询
    }
    schedulePoll(id);
  }

  function renderClaimNote(id, note) {
    const key = findAppByClaimId(id);
    const fallback = key
      ? { asset: key.split("|")[0], address: key.split("|")[1], amount: Number(key.split("|")[2]) }
      : { asset: "ckb", address: "", amount: 0 };
    renderClaim({
      id,
      asset: fallback.asset,
      address: fallback.address || "—",
      amount: fallback.amount,
      status: "",
      batch_status: null,
      tx_hash: null,
      rejection_reason: null,
    }, note);
  }

  function startPolling(id) {
    renderClaimNote(id, "正在查询申请状态…");
    poll(id);
  }

  /* ---------- submit ---------- */

  // 基本输入检查（服务端校验为准）：非空、Pudge 前缀、bech32 字符集。
  function basicAddressCheck(address) {
    if (!address) return "请输入收款地址。";
    if (address.length > 120) return "地址过长。";
    if (!/^ckt1[02-9ac-hj-np-z]+$/.test(address)) {
      return "地址格式不正确：需要 Pudge 测试网地址（ckt1 开头的小写 bech32/bech32m）。";
    }
    return null;
  }

  async function submit() {
    clearError();
    const address = addressInput.value.trim();
    const problem = basicAddressCheck(address);
    if (problem) {
      showError(problem);
      addressInput.focus();
      return;
    }

    const requestId = requestIdForCurrent();
    setBusy(true);
    let res;
    try {
      res = await fetch("/api/claims", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          accept: "application/json",
        },
        body: JSON.stringify({
          asset: currentAsset,
          address,
          amount: currentParams().amount,
          request_id: requestId,
        }),
      });
    } catch {
      setBusy(false);
      showError("网络暂时不可用，本次未确认是否受理。请重试：相同参数会复用原 request_id，不会重复占额度。");
      return;
    }
    setBusy(false);

    if (!res.ok) {
      let detail = `HTTP ${res.status}`;
      try {
        const body = await res.json();
        if (body && body.detail) detail = body.detail;
        else if (body && body.error) detail = body.error;
      } catch { /* 保留 HTTP 状态说明 */ }
      if (res.status === 429) {
        showError(`额度暂时不可用（429）：${detail}`);
      } else if (res.status === 409) {
        showError(`申请冲突（409）：${detail}。修改任一参数即会开启新申请。`);
      } else if (res.status === 400) {
        showError(`请求无效（400）：${detail}`);
      } else {
        showError(`服务暂时不可用（HTTP ${res.status}）：${detail}。可稍后重试。`);
      }
      return;
    }

    const data = await res.json().catch(() => null);
    if (!data || typeof data.id !== "number") {
      showError("服务响应无法解析，请稍后重试。");
      return;
    }
    // 受理成功：记录 ID（按逻辑申请），刷新后可通过 URL hash 或
    // 本机存储恢复查询。
    recordClaimId(currentParams(), data.id);
    history.replaceState(null, "", `#claim=${data.id}`);
    startPolling(data.id);
  }

  form.addEventListener("submit", (e) => {
    e.preventDefault();
    submit();
  });

  /* ---------- init: deep link + restore ---------- */

  const queryAsset = new URLSearchParams(location.search).get("asset");
  const deepLinked = queryAsset === "cwbtc" || queryAsset === "ckb";
  if (deepLinked) {
    setAsset(queryAsset, false);
  }

  // 刷新后恢复：优先 URL hash（#claim=<id>），否则用本机记录里最近一次
  // 提交的申请。申请数据以服务端为准回填表单，再开始轮询。
  const hashMatch = location.hash.match(/^#claim=(\d+)$/);
  const apps = readStore().apps;
  const lastAppKey = (() => {
    const keys = Object.keys(apps);
    for (let i = keys.length - 1; i >= 0; i--) {
      if (apps[keys[i]].claimId) return keys[i];
    }
    return null;
  })();
  const restoreId = hashMatch
    ? Number(hashMatch[1])
    : lastAppKey
      ? apps[lastAppKey].claimId
      : null;

  if (restoreId !== null) {
    renderClaimNote(restoreId, "已恢复上次提交的申请，继续查询状态…");
    (async () => {
      try {
        const res = await fetch(`/api/claims/${restoreId}`);
        if (res.ok) {
          const data = await res.json();
          // 以服务端记录回填表单：资产 Tab、地址、金额。显式 ?asset= 深链
          // 优先：只展示状态，不改动用户选定的资产 Tab。
          if (!deepLinked) {
            addressInput.value = data.address;
            if (data.asset === "ckb" || data.asset === "cwbtc") {
              setAsset(data.asset, false);
            }
            if (data.asset === "ckb") {
              const radio = form.querySelector(`input[name="amount"][value="${data.amount}"]`);
              if (radio) radio.checked = true;
            }
          }
          renderClaim(data);
          if (data.batch_status !== "rejected" && !TERMINAL.has(data.status)) {
            schedulePoll(restoreId);
          }
          return;
        }
      } catch {
        /* 网络不可用时按 renderClaimNote 的提示继续轮询 */
      }
      poll(restoreId);
    })();
  }
})();
