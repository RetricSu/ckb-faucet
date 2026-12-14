/* CKB 测试网水龙头 · Pudge 领取页
 *
 * 同源调用 POST /api/claims、GET /api/claims/{id}、GET /api/config、GET /healthz。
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
  const LANG_STORE_KEY = "faucet.lang.v1";
  const MAX_TRACKED_APPS = 8; // 每个逻辑申请一条记录（参数 → request_id/claim_id）

  const I18N = {
    zh: {
      "title.real": "CKB 测试网水龙头 · Pudge",
      "title.mock": "CKB 测试网水龙头 · 本地演示",
      "brand.aria": "Nervos Faucet 首页",
      "mode.pudgeSr": "（Pudge 实模式）",
      "mode.mockLabel": "本地模拟",
      "nav.aria": "外部资源",
      "nav.docs": "开发文档",
      "nav.explorer": "区块浏览器",
      "nav.mobileAria": "打开导航菜单",
      "nav.mobileDocs": "开发文档 ↗",
      "nav.mobileExplorer": "区块浏览器 ↗",
      "lang.aria": "切换语言",
      "banner.loading": "正在读取服务配置…",
      "banner.mock": "本地模拟环境：交易哈希为确定性模拟结果，不会广播至链上，也不提供区块浏览器链接。",
      "banner.configError": "无法连接水龙头服务（/api/config），已暂停领取。",
      "banner.retry": "重试",
      "masthead.title": "CKB 测试网水龙头",
      "masthead.taglineDual": "为 Pudge 测试网地址发放 CKB 与 cWBTC，通常 1 分钟内确认上链。",
      "masthead.taglineCkbOnly": "为 Pudge 测试网地址发放 CKB，通常 1 分钟内确认上链。",
      "masthead.taglineMock": "本地模拟环境 · 在同一页面体验 CKB 与 cWBTC 领取流程",
      "claim.sectionAria": "领取资产",
      "claim.selectAsset": "选择资产",
      "tab.ckbSub": "原生代币",
      "tab.cwbtcSub": "跨链 BTC 资产",
      "tab.unavailable": "暂未开放",
      "form.addressLabel": "收款地址",
      "form.addressTag": "Pudge 测试网",
      "form.paste": "粘贴",
      "form.amountLegend": "领取数量",
      "ckb.quotaHint": "每地址每月 300,000 CKB · 每 IP 24 小时 600,000 CKB",
      "ckb.viewRules": "查看规则",
      "cwbtc.fixedTag": "固定数量",
      "cwbtc.quotaHint": "每地址 10 分钟限 1 笔，24 小时最多 3 笔；仅支持标准 secp256k1 锁地址。",
      "cwbtc.guide": "Fiber cWBTC 使用指南",
      "cwbtc.unavailable": "当前仅开放 CKB 领取，cWBTC 暂未开放。",
      "submit.cwbtc": "领取 100 cWBTC",
      "submit.ckb": "领取 {amount} CKB",
      "submit.busy": "提交中…",
      "addr.tooLong": "地址过长，请检查是否粘贴了多余内容",
      "addr.notTestnet": "这不是测试网地址（应以 ckt1 开头）",
      "addr.invalidChars": "地址包含无效字符，请使用小写 bech32/bech32m 地址",
      "addr.valid": "✓ 测试网地址格式有效",
      "rail.aria": "申请进度与结果",
      "rail.title": "当前申请",
      "rail.hint": "实时追踪",
      "rail.emptyDesc": "提交领取申请后，这里会实时展示交易从受理到确认上链的每一步。",
      "step.queued": "已受理",
      "step.batched": "已组批",
      "step.broadcast": "已广播",
      "step.confirmed": "已上链",
      "steps.aria": "发放进度",
      "status.aria": "申请状态",
      "status.queued": "等待组批",
      "status.batched": "已组批",
      "status.broadcastReal": "已广播（Pudge 交易池）",
      "status.broadcastMock": "已广播",
      "status.confirmedReal": "已上链",
      "status.confirmedMock": "已上链（本地模拟）",
      "status.failed": "发放失败",
      "status.checking": "查询中",
      "claim.heading": "申请 #{id}",
      "claim.asset": "资产",
      "claim.amount": "金额",
      "claim.address": "收款地址",
      "claim.txHash": "交易哈希",
      "claim.reason": "原因",
      "claim.copy": "复制",
      "claim.copied": "✓ 已复制",
      "claim.copyFailed": "复制失败",
      "claim.explorer": "区块浏览器 ↗",
      "claim.hashHintReal": "Pudge（ckb_testnet）链上交易，可在区块浏览器核对。",
      "claim.hashHintMock": "本地模拟哈希，仅可复制核对，无链上链接。",
      "claim.hashHintNoConfig": "交易哈希已记录，服务配置恢复后可查看链上链接。",
      "claim.retry": "重新提交",
      "elapsed.sec": "已用时 {s}s",
      "elapsed.minSec": "已用时 {m}m {s}s",
      "recent.title": "本浏览器最近申请",
      "note.checking": "正在查询申请状态…",
      "note.restored": "已恢复上次提交的申请，继续查询状态…",
      "note.networkRetry": "网络暂时不可用，自动重试中…",
      "note.notFound": "未找到该申请记录。",
      "note.httpRetry": "查询暂时失败（HTTP {status}），自动重试中…",
      "err.emptyAddress": "请输入收款地址。",
      "err.tooLongAddress": "地址过长，请检查输入。",
      "err.invalidAddress": "地址格式不正确：需要 Pudge 测试网地址（以 ckt1 开头的小写 bech32/bech32m）。",
      "err.rateLimit": "已达到领取上限：{detail}。额度会按规则自动恢复（429）。",
      "err.conflict": "申请与之前记录冲突：{detail}。修改地址或数量后可重新提交（409）。",
      "err.badRequest": "请求无效：{detail}（400）。",
      "err.serverError": "服务暂时不可用，请稍后再试（HTTP {status}）。",
      "err.badResponse": "服务响应无法解析，请稍后重试。",
      "err.network": "网络中断，无法确认是否已提交。直接重试即可，不会重复领取。",
      "quota.title": "额度规则",
      "quota.colAsset": "资产",
      "quota.colPerClaim": "单次数量",
      "quota.colPerAddr": "地址限额",
      "quota.colIpGlobal": "IP / 全局限额",
      "quota.ckbAddr": "自然月 300,000 CKB（北京时间）",
      "quota.ckbIp": "滚动 24 小时 600,000 CKB",
      "quota.cwbtcPerClaim": "固定 100 cWBTC",
      "quota.cwbtcAddr": "冷却 10 分钟 · 24 小时 3 笔",
      "quota.cwbtcIp": "冷却 60 秒 · 24 小时 IP 30 笔 / 全局 200 笔",
      "quota.footnote": "额度在受理时即占用，重复提交同一申请不会重复扣除。实际可领额度以服务端校验为准。",
      "faq.title": "常见问题",
      "faq.q1": "提交后多久能到账？",
      "faq.a1": "水龙头会按批次打包并广播交易，正常情况下约 30 秒至 1 分钟内即可在 Pudge 测试网确认上链。",
      "faq.q2": "重复点击提交会多扣额度吗？",
      "faq.a2": "不会。相同的资产、地址与数量会被自动识别为同一次申请，不会重复占用你的领取额度；修改任一参数才会发起新申请。",
      "faq.q3": "支持哪些格式的收款地址？",
      "faq.a3": "仅支持 Pudge 测试网地址（以 <code>ckt1</code> 开头）。同一私钥对应的旧版短地址与 CKB2021 全地址会被视为同一收款人共享额度；cWBTC 仅支持标准 secp256k1 锁地址。",
      "faq.q4": "cWBTC 是什么，如何使用？",
      "faq.a4": 'cWBTC 是测试网上的跨链 BTC 测试资产，可用于 Fiber 支付通道等场景。详情可查阅 <a href="https://www.fiber.world/docs/build/cwbtc-payment" target="_blank" rel="noopener">Fiber cWBTC 使用指南 ↗</a>。',
      "faq.q5": "刷新页面后申请进度会丢失吗？",
      "faq.a5": "不会。当前浏览器会自动记住最近的申请记录，刷新或重新打开页面后可继续查看确认进度与交易哈希。",
      "footer.disclaimer": "测试网资产无真实价值 · 仅供开发测试使用",
      "footer.healthPrefix": "服务状态",
      "footer.healthOk": "正常",
      "footer.healthError": "异常",
    },
    en: {
      "title.real": "CKB Testnet Faucet · Pudge",
      "title.mock": "CKB Testnet Faucet · Local Demo",
      "brand.aria": "Nervos Faucet Home",
      "mode.pudgeSr": " (Pudge live mode)",
      "mode.mockLabel": "Local Mock",
      "nav.aria": "External links",
      "nav.docs": "Docs",
      "nav.explorer": "Explorer",
      "nav.mobileAria": "Open navigation menu",
      "nav.mobileDocs": "Docs ↗",
      "nav.mobileExplorer": "Explorer ↗",
      "lang.aria": "Switch language",
      "banner.loading": "Loading service configuration…",
      "banner.mock": "Local mock mode: transaction hashes are deterministic simulations, not broadcast on-chain, with no explorer links.",
      "banner.configError": "Unable to reach the faucet service (/api/config). Claims are paused.",
      "banner.retry": "Retry",
      "masthead.title": "CKB Testnet Faucet",
      "masthead.taglineDual": "Claim CKB and cWBTC for Pudge Testnet addresses, typically confirmed on-chain within 1 minute.",
      "masthead.taglineCkbOnly": "Claim CKB for Pudge Testnet addresses, typically confirmed on-chain within 1 minute.",
      "masthead.taglineMock": "Local mock environment · Try the CKB and cWBTC claim flow on one page",
      "claim.sectionAria": "Claim assets",
      "claim.selectAsset": "Select Asset",
      "tab.ckbSub": "Native Token",
      "tab.cwbtcSub": "Bridged BTC",
      "tab.unavailable": "Unavailable",
      "form.addressLabel": "Recipient Address",
      "form.addressTag": "Pudge Testnet",
      "form.paste": "Paste",
      "form.amountLegend": "Amount",
      "ckb.quotaHint": "300,000 CKB / address / month · 600,000 CKB / IP / 24h",
      "ckb.viewRules": "View rules",
      "cwbtc.fixedTag": "Fixed",
      "cwbtc.quotaHint": "1 claim per 10 min and up to 3 per 24h per address; standard secp256k1 lock addresses only.",
      "cwbtc.guide": "Fiber cWBTC Guide",
      "cwbtc.unavailable": "Only CKB claims are currently enabled; cWBTC is temporarily unavailable.",
      "submit.cwbtc": "Claim 100 cWBTC",
      "submit.ckb": "Claim {amount} CKB",
      "submit.busy": "Submitting…",
      "addr.tooLong": "Address is too long. Check for extra pasted text.",
      "addr.notTestnet": "Not a testnet address (must start with ckt1)",
      "addr.invalidChars": "Invalid characters. Use a lowercase bech32/bech32m address.",
      "addr.valid": "✓ Valid testnet address format",
      "rail.aria": "Claim progress and status",
      "rail.title": "Current Claim",
      "rail.hint": "Live tracking",
      "rail.emptyDesc": "Submit a claim to track every step from intake to on-chain confirmation in real time.",
      "step.queued": "Queued",
      "step.batched": "Batched",
      "step.broadcast": "Broadcast",
      "step.confirmed": "Confirmed",
      "steps.aria": "Fulfillment progress",
      "status.aria": "Claim status",
      "status.queued": "Queued",
      "status.batched": "Batched",
      "status.broadcastReal": "Broadcast (Pudge mempool)",
      "status.broadcastMock": "Broadcast",
      "status.confirmedReal": "Confirmed",
      "status.confirmedMock": "Confirmed (Local Mock)",
      "status.failed": "Failed",
      "status.checking": "Checking",
      "claim.heading": "Claim #{id}",
      "claim.asset": "Asset",
      "claim.amount": "Amount",
      "claim.address": "Address",
      "claim.txHash": "Tx Hash",
      "claim.reason": "Reason",
      "claim.copy": "Copy",
      "claim.copied": "✓ Copied",
      "claim.copyFailed": "Copy failed",
      "claim.explorer": "Explorer ↗",
      "claim.hashHintReal": "On-chain Pudge (ckb_testnet) transaction. Verify in the block explorer.",
      "claim.hashHintMock": "Local mock hash for verification only; no on-chain explorer link.",
      "claim.hashHintNoConfig": "Tx hash recorded. Explorer link will appear once service config is restored.",
      "claim.retry": "Submit Again",
      "elapsed.sec": "Elapsed {s}s",
      "elapsed.minSec": "Elapsed {m}m {s}s",
      "recent.title": "Recent Claims (This Browser)",
      "note.checking": "Checking claim status…",
      "note.restored": "Restored your previous claim. Checking status…",
      "note.networkRetry": "Network unavailable. Retrying automatically…",
      "note.notFound": "Claim record not found.",
      "note.httpRetry": "Status check failed (HTTP {status}). Retrying…",
      "err.emptyAddress": "Please enter a recipient address.",
      "err.tooLongAddress": "Address is too long. Please check your input.",
      "err.invalidAddress": "Invalid address format: expected a Pudge testnet address (lowercase bech32/bech32m starting with ckt1).",
      "err.rateLimit": "Rate limit reached: {detail}. Quotas reset automatically per rules (429).",
      "err.conflict": "Request conflicts with an existing claim: {detail}. Change address or amount to retry (409).",
      "err.badRequest": "Invalid request: {detail} (400).",
      "err.serverError": "Service temporarily unavailable. Please try again later (HTTP {status}).",
      "err.badResponse": "Unable to parse server response. Please try again later.",
      "err.network": "Network error — submission status is uncertain. Retrying is safe and will not duplicate your claim.",
      "quota.title": "Quota Rules",
      "quota.colAsset": "Asset",
      "quota.colPerClaim": "Per Claim",
      "quota.colPerAddr": "Per Address",
      "quota.colIpGlobal": "IP / Global Limit",
      "quota.ckbAddr": "300,000 CKB / calendar month (UTC+8)",
      "quota.ckbIp": "600,000 CKB / rolling 24h",
      "quota.cwbtcPerClaim": "Fixed 100 cWBTC",
      "quota.cwbtcAddr": "10m cooldown · 3 claims / 24h",
      "quota.cwbtcIp": "60s cooldown · 30 / IP / 24h · 200 global / 24h",
      "quota.footnote": "Quota is reserved upon intake; resubmitting the same claim will not double-deduct. Final eligibility is enforced by the server.",
      "faq.title": "FAQ",
      "faq.q1": "How long does confirmation take?",
      "faq.a1": "The faucet batches and broadcasts transactions automatically. Confirmation on Pudge Testnet typically takes 30 seconds to 1 minute.",
      "faq.q2": "Will clicking Submit multiple times deduct extra quota?",
      "faq.a2": "No. Identical asset, address, and amount parameters are deduplicated as the same request and will not consume extra quota. Changing any parameter starts a new claim.",
      "faq.q3": "Which address formats are supported?",
      "faq.a3": "Only Pudge Testnet addresses (starting with <code>ckt1</code>) are supported. Legacy short and CKB2021 full addresses derived from the same lock share a quota; cWBTC requires a standard secp256k1 lock address.",
      "faq.q4": "What is cWBTC and how do I use it?",
      "faq.a4": 'cWBTC is a bridged BTC test asset on Pudge Testnet, used for Fiber payment channels and testing. See the <a href="https://www.fiber.world/docs/build/cwbtc-payment" target="_blank" rel="noopener">Fiber cWBTC Guide ↗</a>.',
      "faq.q5": "Will I lose my claim status if I refresh the page?",
      "faq.a5": "No. This browser remembers your recent claims automatically, so you can refresh or return later to check confirmation progress and the transaction hash.",
      "footer.disclaimer": "Testnet assets have no real value · For development & testing only",
      "footer.healthPrefix": "Service",
      "footer.healthOk": "Operational",
      "footer.healthError": "Degraded",
    },
  };

  function normalizeLang(raw) {
    if (!raw || typeof raw !== "string") return null;
    const v = raw.trim().toLowerCase();
    if (v === "en" || v.startsWith("en-")) return "en";
    if (v === "zh" || v.startsWith("zh-")) return "zh";
    return null;
  }

  function detectInitialLang() {
    const queryLang = normalizeLang(new URLSearchParams(location.search).get("lang"));
    if (queryLang) return queryLang;
    try {
      const saved = normalizeLang(localStorage.getItem(LANG_STORE_KEY));
      if (saved) return saved;
    } catch {
      /* 存储不可用时回退默认语言 */
    }
    return "zh";
  }

  let currentLang = detectInitialLang();

  function t(key, vars) {
    const dict = I18N[currentLang] || I18N.zh;
    let str = dict[key] !== undefined ? dict[key] : I18N.zh[key] || key;
    if (vars) {
      for (const k of Object.keys(vars)) {
        str = str.replaceAll(`{${k}}`, String(vars[k]));
      }
    }
    return str;
  }

  function statusLabel(status) {
    if (status === "queued") return t("status.queued");
    if (status === "batched") return t("status.batched");
    if (status === "broadcast") {
      return service.mode === "mock" ? t("status.broadcastMock") : t("status.broadcastReal");
    }
    if (status === "confirmed") {
      return service.mode === "mock" ? t("status.confirmedMock") : t("status.confirmedReal");
    }
    if (status === "failed") return t("status.failed");
    return status;
  }

  const TERMINAL = new Set(["confirmed", "failed"]);

  const service = {
    mode: "pudge-real",
    network: "ckb_testnet",
    explorer: "https://testnet.explorer.nervos.org",
    assets: ["ckb", "cwbtc"],
    ready: false,
    configError: false,
  };
  let healthOk = true;

  const $ = (sel) => document.querySelector(sel);
  const tabs = [...document.querySelectorAll('[role="tab"]')];
  const panel = $("#claim-panel");
  const form = $("#claim-form");
  const addressInput = $("#address");
  const addressFeedback = $("#address-feedback");
  const inputWrap = addressInput ? addressInput.closest(".input-wrap") : null;
  const pasteBtn = $("#paste-btn");
  const amountCkb = $("#amount-ckb");
  const amountCwbtc = $("#amount-cwbtc");
  const submitBtn = $("#submit");
  const errorBox = $("#error");
  const statusBox = $("#status");
  const emptyState = $("#status-empty");
  const recentSection = $("#recent-claims");
  const recentList = $("#recent-list");
  const modeBanner = $("#mode-banner");
  const modeBannerText = $("#mode-banner-text");
  const configRetryBtn = $("#config-retry");
  const navExplorer = $("#nav-explorer");
  const mobileNavExplorer = $("#mobile-nav-explorer");
  const langButtons = [...document.querySelectorAll("[data-lang]")];

  let currentAsset = "ckb";
  let pollTimer = null;
  let elapsedTimer = null;
  let pollGen = 0; // 查询代际：只有最新一代可更新 UI 并安排下一轮
  let inflight = false; // 提交防重入
  let lastRendered = null; // 最近一次渲染输入，供迟到的服务模式配置补齐链接
  let lastError = null; // 最近一次错误文案键，供语言切换重绘
  let activeClaimId = null;
  const recentStatusCache = new Map(); // claimId -> { status, batch_status }

  function isAssetAvailable(asset) {
    return service.ready && (service.mode !== "pudge-real" || service.assets.includes(asset));
  }

  function updateExplorerLinks() {
    const url = service.explorer || null;
    for (const el of [navExplorer, mobileNavExplorer]) {
      if (!el) continue;
      if (url) {
        el.href = url;
        el.hidden = false;
      } else {
        el.hidden = true;
      }
    }
  }

  function setModePill(mode, label, srText) {
    const modePill = $("#mode-pill");
    if (!modePill) return;
    modePill.dataset.mode = mode;
    const textEl = modePill.querySelector(".mode-label");
    if (textEl) textEl.textContent = label;
    else modePill.textContent = label;
    const srEl = $("#mode-sr");
    if (srEl) srEl.textContent = srText || "";
  }

  function applyServiceConfig() {
    service.ready = true;
    service.configError = false;
    if (modeBanner) modeBanner.classList.remove("is-error");
    if (configRetryBtn) configRetryBtn.hidden = true;

    if (service.mode === "mock") {
      // 仅测试专用 local-mock 构建会返回该模式。
      document.title = t("title.mock");
      service.explorer = null;
      updateExplorerLinks();
      const tagline = $(".tagline");
      if (tagline) tagline.textContent = t("masthead.taglineMock");
      if (modeBanner && modeBannerText) {
        modeBannerText.textContent = t("banner.mock");
        modeBanner.hidden = false;
      }
      setModePill("local-mock", t("mode.mockLabel"), "");
      setBusy(inflight);
      if (lastRendered) renderClaim(lastRendered.data, lastRendered.extraNote);
      return;
    }

    document.title = t("title.real");
    const hasCwbtc = service.assets.includes("cwbtc");
    updateExplorerLinks();

    const tagline = $(".tagline");
    if (tagline) {
      tagline.textContent = hasCwbtc
        ? t("masthead.taglineDual")
        : t("masthead.taglineCkbOnly");
    }
    if (modeBanner) {
      modeBanner.hidden = true;
    }
    const cwbtcTab = $("#tab-cwbtc");
    if (cwbtcTab) {
      cwbtcTab.setAttribute("aria-disabled", String(!hasCwbtc));
      cwbtcTab.title = hasCwbtc ? "" : t("cwbtc.unavailable");
      if (!hasCwbtc) cwbtcTab.tabIndex = 0;
    }
    const disabledBadge = $("#cwbtc-disabled-badge");
    if (disabledBadge) disabledBadge.hidden = hasCwbtc;
    const unavailableHint = $("#cwbtc-unavailable");
    if (unavailableHint) unavailableHint.hidden = hasCwbtc;

    setModePill("pudge-real", "Pudge Testnet", t("mode.pudgeSr"));
    setBusy(inflight);
    // 若申请先于 /api/config 返回，补齐实模式文案与区块浏览器链接。
    if (lastRendered) renderClaim(lastRendered.data, lastRendered.extraNote);
  }

  function renderHealthStatus() {
    const el = $("#health-status");
    const label = $("#health-label");
    if (el) {
      if (healthOk) delete el.dataset.health;
      else el.dataset.health = "error";
    }
    if (label) label.textContent = healthOk ? t("footer.healthOk") : t("footer.healthError");
  }

  function applyStaticTranslations() {
    document.documentElement.lang = currentLang === "en" ? "en" : "zh-CN";
    document.title = service.mode === "mock" ? t("title.mock") : t("title.real");
    document.querySelectorAll("[data-i18n]").forEach((el) => {
      el.textContent = t(el.dataset.i18n);
    });
    document.querySelectorAll("[data-i18n-html]").forEach((el) => {
      el.innerHTML = t(el.dataset.i18nHtml);
    });
    document.querySelectorAll("[data-i18n-aria]").forEach((el) => {
      el.setAttribute("aria-label", t(el.dataset.i18nAria));
    });
    document.querySelectorAll("[data-i18n-label]").forEach((el) => {
      el.setAttribute("data-label", t(el.dataset.i18nLabel));
    });
    for (const btn of langButtons) {
      const active = btn.dataset.lang === currentLang;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-pressed", String(active));
    }
  }

  function applyLanguage(lang, persist) {
    const next = normalizeLang(lang) || "zh";
    currentLang = next;
    if (persist) {
      try {
        localStorage.setItem(LANG_STORE_KEY, next);
      } catch {
        /* 存储不可用时仅在当前页生效 */
      }
      const params = new URLSearchParams(location.search);
      if (params.has("lang")) {
        params.set("lang", next);
        history.replaceState(null, "", `/?${params.toString()}${location.hash}`);
      }
    }
    applyStaticTranslations();
    renderHealthStatus();
    if (service.ready) {
      applyServiceConfig();
    } else {
      const tagline = $(".tagline");
      if (tagline) tagline.textContent = t("masthead.taglineDual");
      setModePill("pudge-real", "Pudge Testnet", t("mode.pudgeSr"));
      if (service.configError && modeBannerText) {
        modeBannerText.textContent = t("banner.configError");
      }
      setBusy(inflight);
      if (lastRendered) renderClaim(lastRendered.data, lastRendered.extraNote);
    }
    updateAddressFeedback();
    if (lastError) showError(lastError.key, lastError.vars);
  }

  langButtons.forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = btn.dataset.lang;
      const details = btn.closest("details");
      if (details) details.open = false;
      if (target && target !== currentLang) {
        applyLanguage(target, true);
      }
    });
  });

  function loadServiceConfig() {
    if (configRetryBtn) configRetryBtn.disabled = true;
    fetch("/api/config")
      .then((res) => (res.ok ? res.json() : null))
      .then((cfg) => {
        if (cfg && typeof cfg.mode === "string") {
          service.mode = cfg.mode;
          service.network = cfg.network || cfg.mode;
          service.explorer = cfg.explorer || null;
          service.assets = Array.isArray(cfg.assets) ? cfg.assets : ["ckb", "cwbtc"];
          applyServiceConfig();
        } else {
          throw new Error("invalid /api/config");
        }
      })
      .catch(() => {
        // 配置读取失败时保持禁用提交，绝不回退为本地模拟文案。
        service.configError = true;
        if (modeBanner && modeBannerText) {
          modeBannerText.textContent = t("banner.configError");
          modeBanner.classList.add("is-error");
          modeBanner.hidden = false;
        }
        if (configRetryBtn) {
          configRetryBtn.hidden = false;
          configRetryBtn.disabled = false;
        }
        setBusy(inflight);
      });
  }

  if (configRetryBtn) {
    configRetryBtn.addEventListener("click", () => loadServiceConfig());
  }
  loadServiceConfig();

  // 页脚服务健康度（一次性探测，不阻塞主流程）
  fetch("/healthz")
    .then((res) => {
      if (!res.ok) throw new Error("unhealthy");
    })
    .catch(() => {
      healthOk = false;
      renderHealthStatus();
    });

  /* ---------- storage ---------- */

  // 内存缓存兜底：localStorage 不可用时，request_id 复用与申请 ID 记录
  // 仍在本页面生命周期内有效（刷新后无法恢复，属预期退化）。
  const cache = { apps: {} };

  function readApps() {
    try {
      const raw = localStorage.getItem(STORE_KEY);
      const parsed = raw ? JSON.parse(raw) : null;
      if (parsed && parsed.apps && typeof parsed.apps === "object") {
        cache.apps = parsed.apps;
      }
    } catch {
      /* 存储不可用时沿用内存缓存 */
    }
    return cache.apps;
  }

  function writeApps(apps) {
    cache.apps = apps;
    try {
      localStorage.setItem(STORE_KEY, JSON.stringify({ apps }));
    } catch {
      /* 仅内存生效 */
    }
  }

  /* ---------- request_id ---------- */

  // 逻辑申请的键：资产 + 地址 + 金额。相同键复用原 request_id（服务端按
  // request_id 幂等去重，不重复占额度）；键变化才生成新 ID 开启新申请。
  function appKey(p) {
    return `${p.asset}|${p.address}|${p.amount}`;
  }

  function findAppByClaimId(id) {
    const apps = readApps();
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
    const checked = form.querySelector('input[name="amount"]:checked');
    const amount = currentAsset === "ckb" ? Number(checked ? checked.value : 10000) : 100;
    return { asset: currentAsset, address: addressInput.value.trim(), amount };
  }

  // 同一逻辑申请（资产+地址+金额）复用原 request_id；修改任一参数才换新
  // ID 开启新申请。各逻辑申请并存（如先 CKB 再 cWBTC 再回 CKB），互不覆盖。
  function requestIdForParams(p) {
    const key = appKey(p);
    const apps = readApps();
    if (apps[key] && apps[key].requestId) {
      return apps[key].requestId;
    }
    const requestId = uuid();
    const next = Object.assign({}, apps);
    const keys = Object.keys(next);
    if (keys.length >= MAX_TRACKED_APPS) delete next[keys[0]];
    next[key] = { requestId, claimId: null };
    writeApps(next);
    return requestId;
  }

  // 受理成功：把申请 ID 记到提交快照的参数名下（不是当前表单值），供
  // 刷新后恢复查询。
  function recordClaimId(params, claimId) {
    const apps = Object.assign({}, readApps());
    const key = appKey(params);
    const prev = apps[key] || {};
    apps[key] = Object.assign({}, prev, { claimId });
    writeApps(apps);
  }

  /* ---------- paste & live address validation ---------- */

  if (pasteBtn && navigator.clipboard && typeof navigator.clipboard.readText === "function") {
    pasteBtn.hidden = false;
    if (inputWrap) inputWrap.classList.add("has-paste");
    pasteBtn.addEventListener("click", async () => {
      try {
        const text = (await navigator.clipboard.readText()).trim();
        if (text) {
          addressInput.value = text;
          updateAddressFeedback();
          clearError();
          addressInput.focus();
        }
      } catch {
        addressInput.focus();
      }
    });
  }

  function updateAddressFeedback() {
    if (!addressFeedback) return;
    const val = addressInput.value.trim();
    if (!val) {
      addressFeedback.hidden = true;
      addressFeedback.textContent = "";
      addressFeedback.className = "field-feedback";
      addressInput.removeAttribute("aria-invalid");
      return;
    }
    if (val.length > 120) {
      addressFeedback.textContent = t("addr.tooLong");
      addressFeedback.className = "field-feedback is-invalid";
      addressFeedback.hidden = false;
      addressInput.setAttribute("aria-invalid", "true");
      return;
    }
    if (!val.startsWith("ckt1")) {
      addressFeedback.textContent = t("addr.notTestnet");
      addressFeedback.className = "field-feedback is-invalid";
      addressFeedback.hidden = false;
      addressInput.setAttribute("aria-invalid", "true");
      return;
    }
    if (!/^ckt1[02-9ac-hj-np-z]+$/.test(val)) {
      addressFeedback.textContent = t("addr.invalidChars");
      addressFeedback.className = "field-feedback is-invalid";
      addressFeedback.hidden = false;
      addressInput.setAttribute("aria-invalid", "true");
      return;
    }
    if (val.length < 40) {
      addressFeedback.hidden = true;
      addressFeedback.textContent = "";
      addressInput.removeAttribute("aria-invalid");
      return;
    }
    addressFeedback.textContent = t("addr.valid");
    addressFeedback.className = "field-feedback is-valid";
    addressFeedback.hidden = false;
    addressInput.removeAttribute("aria-invalid");
  }

  addressInput.addEventListener("input", () => {
    updateAddressFeedback();
    clearError();
  });

  /* ---------- tabs & dynamic CTA ---------- */

  function formatSubmitLabel() {
    const p = currentParams();
    if (p.asset === "cwbtc") return t("submit.cwbtc");
    return t("submit.ckb", { amount: Number(p.amount).toLocaleString("en-US") });
  }

  function setBusy(busy) {
    submitBtn.disabled = busy || !isAssetAvailable(currentAsset);
    if (busy) {
      submitBtn.innerHTML = `<span class="btn-spinner" aria-hidden="true"></span><span>${escapeHtml(t("submit.busy"))}</span>`;
    } else {
      submitBtn.textContent = formatSubmitLabel();
    }
  }

  form.querySelectorAll('input[name="amount"]').forEach((radio) => {
    radio.addEventListener("change", () => {
      if (!inflight) setBusy(false);
    });
  });

  function setAsset(asset, updateUrl) {
    currentAsset = asset;
    // 未开放的资产 Tab 保持可聚焦（aria-disabled=true），键盘用户仍能
    // 移到该 Tab 并读到「暂未开放」提示；可用 Tab 维持漫游 tabindex。
    for (const tab of tabs) {
      const selected = tab.dataset.asset === asset;
      tab.setAttribute("aria-selected", String(selected));
      const disabled = tab.getAttribute("aria-disabled") === "true";
      tab.tabIndex = selected || disabled ? 0 : -1;
    }
    panel.setAttribute("aria-labelledby", `tab-${asset}`);
    amountCkb.hidden = asset !== "ckb";
    amountCwbtc.hidden = asset !== "cwbtc";
    setBusy(inflight);
    if (updateUrl) {
      // 更新查询参数时保留既有参数（如 ?lang=）与 #claim= 哈希，刷新恢复不丢申请 ID
      const params = new URLSearchParams(location.search);
      if (asset === "ckb") params.delete("asset");
      else params.set("asset", asset);
      const qs = params.toString();
      const base = qs ? `/?${qs}` : "/";
      history.replaceState(null, "", base + location.hash);
    }
  }

  tabs.forEach((tab) => {
    tab.addEventListener("click", () => setAsset(tab.dataset.asset, true));
    tab.addEventListener("keydown", (e) => {
      if (!["ArrowRight", "ArrowLeft", "Home", "End"].includes(e.key)) return;
      e.preventDefault();
      // 循环方向键覆盖全部 Tab（含未开放 Tab，保证聚焦未开放 Tab 后仍能
      // 用方向键切回 CKB，不形成键盘陷阱）；Home/End 跳到首/末可用 Tab。
      const isDisabled = (t) => t.getAttribute("aria-disabled") === "true";
      const cur = tabs.indexOf(tab);
      let next = cur;
      if (e.key === "Home") next = tabs.findIndex((t) => !isDisabled(t));
      else if (e.key === "End") next = tabs.findLastIndex((t) => !isDisabled(t));
      else if (e.key === "ArrowRight") next = (cur + 1) % tabs.length;
      else if (e.key === "ArrowLeft") next = (cur - 1 + tabs.length) % tabs.length;
      if (next < 0) next = 0;
      tabs[next].focus();
      setAsset(tabs[next].dataset.asset, true);
    });
  });

  /* ---------- errors ---------- */

  const ERROR_SVG =
    '<svg class="error-icon" viewBox="0 0 16 16" width="15" height="15" fill="none" aria-hidden="true">' +
    '<circle cx="8" cy="8" r="6.5" stroke="currentColor" stroke-width="1.4"/>' +
    '<path d="M8 4.8v3.8M8 11.1v.3" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>' +
    "</svg>";

  function showError(key, vars) {
    lastError = { key, vars };
    const message = t(key, vars);
    errorBox.innerHTML = `${ERROR_SVG}<span>${escapeHtml(message)}</span>`;
    errorBox.hidden = false;
  }

  function clearError() {
    lastError = null;
    errorBox.hidden = true;
    errorBox.textContent = "";
  }

  /* ---------- status rendering ---------- */

  function escapeHtml(s) {
    return String(s ?? "").replace(/[&<>"']/g, (c) => ({
      "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
    }[c]));
  }

  function formatLocalTime(epochSec) {
    if (typeof epochSec !== "number" || !Number.isFinite(epochSec)) return "";
    const d = new Date(epochSec * 1000);
    if (Number.isNaN(d.getTime())) return "";
    const pad = (n) => String(n).padStart(2, "0");
    return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
  }

  function formatElapsed(epochSec) {
    if (typeof epochSec !== "number" || !Number.isFinite(epochSec)) return "";
    const sec = Math.max(0, Math.floor(Date.now() / 1000 - epochSec));
    if (sec < 60) return t("elapsed.sec", { s: sec });
    const m = Math.floor(sec / 60);
    const s = sec % 60;
    return t("elapsed.minSec", { m, s });
  }

  function stopElapsedTimer() {
    if (elapsedTimer !== null) {
      clearInterval(elapsedTimer);
      elapsedTimer = null;
    }
  }

  const CHECK_SVG =
    '<svg viewBox="0 0 12 12" width="10" height="10" fill="none" aria-hidden="true">' +
    '<path d="M2.5 6.2 4.9 8.6 9.5 3.6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>' +
    "</svg>";

  // 四段竖向时间线：已受理 → 已组批 → 已广播 → 已上链。
  const PROGRESS_STEPS = ["queued", "batched", "broadcast", "confirmed"];
  const PROGRESS_KEYS = ["step.queued", "step.batched", "step.broadcast", "step.confirmed"];

  function renderSteps(stateKey, hasStatus, createdAt) {
    const failed = stateKey === "failed" || stateKey === "rejected";
    const activeIdx = PROGRESS_STEPS.indexOf(stateKey);
    const createdStr = formatLocalTime(createdAt);
    const isTerminal = failed || stateKey === "confirmed";

    // 公共接口把 batched/broadcast 阶段的拒绝统一记为 claims.status='failed'，
    // 不暴露具体失败阶段；失败态只标整体失败，不误指某一阶段。
    const items = PROGRESS_KEYS.map((key, i) => {
      const name = t(key);
      let cls = "";
      if (failed) {
        cls = "is-muted";
      } else if (!hasStatus) {
        if (i === 0) cls = "is-current";
      } else if (stateKey === "confirmed" || i < activeIdx) {
        cls = "is-done";
      } else if (i === activeIdx) {
        cls = "is-current";
      }
      const icon = cls === "is-done" ? CHECK_SVG : "";
      let meta = "";
      if (i === 0 && createdStr && !failed) {
        meta = `<span class="step-meta">${escapeHtml(createdStr)}</span>`;
      } else if (cls === "is-current" && !isTerminal && typeof createdAt === "number") {
        meta = `<span class="step-meta" data-elapsed="${createdAt}">${escapeHtml(formatElapsed(createdAt))}</span>`;
      }
      return (
        `<li class="claim-step${cls ? " " + cls : ""}">` +
        `<span class="step-node" aria-hidden="true">${icon}</span>` +
        `<span class="step-label">${escapeHtml(name)}</span>` +
        meta +
        `</li>`
      );
    }).join("");
    return `<ol class="claim-steps${failed ? " has-failed" : ""}" aria-label="${escapeHtml(t("steps.aria"))}">${items}</ol>`;
  }

  function resolveNote(extraNote) {
    if (!extraNote) return "";
    if (typeof extraNote === "string") return extraNote;
    return t(extraNote.key, extraNote.vars);
  }

  function renderClaim(data, extraNote) {
    lastRendered = { data, extraNote };
    activeClaimId = data.id;
    stopElapsedTimer();

    const rejected = data.batch_status === "rejected";
    const stateKey = rejected ? "rejected" : data.status;
    const hasStatus = Boolean(data.status);
    const label = !hasStatus
      ? t("status.checking")
      : rejected
        ? statusLabel("failed")
        : statusLabel(data.status);

    if (hasStatus) {
      recentStatusCache.set(data.id, { status: data.status, batch_status: data.batch_status });
    }

    const assetLabel = data.asset === "ckb" ? "CKB" : "cWBTC";
    let html = `<div class="status-top"><h2>${escapeHtml(t("claim.heading", { id: data.id }))}</h2>` +
      `<span class="state" data-state="${escapeHtml(hasStatus ? stateKey : "pending")}">${escapeHtml(label)}</span></div>`;
    html += renderSteps(stateKey, hasStatus, data.created_at);
    html += `<dl>`;
    html += `<dt>${escapeHtml(t("claim.asset"))}</dt><dd>${assetLabel}</dd>`;
    html += `<dt>${escapeHtml(t("claim.amount"))}</dt><dd>${Number(data.amount).toLocaleString("en-US")} ${assetLabel}</dd>`;
    html += `<dt>${escapeHtml(t("claim.address"))}</dt><dd class="mono">${escapeHtml(data.address)}</dd>`;
    if (data.tx_hash) {
      const link = service.explorer
        ? `${service.explorer}/transaction/${encodeURIComponent(data.tx_hash)}`
        : null;
      const hashHint = link
        ? t("claim.hashHintReal")
        : service.mode === "mock"
          ? t("claim.hashHintMock")
          : t("claim.hashHintNoConfig");
      html += `<dt>${escapeHtml(t("claim.txHash"))}</dt><dd><div class="hash-row">` +
        `<span class="mono">${escapeHtml(data.tx_hash)}</span>` +
        `<button type="button" class="secondary" data-copy="${escapeHtml(data.tx_hash)}">${escapeHtml(t("claim.copy"))}</button>` +
        (link ? `<a class="secondary" href="${escapeHtml(link)}" target="_blank" rel="noopener">${escapeHtml(t("claim.explorer"))}</a>` : "") +
        `</div><p class="hint">${escapeHtml(hashHint)}</p></dd>`;
    }
    if (rejected && data.rejection_reason) {
      html += `<dt>${escapeHtml(t("claim.reason"))}</dt><dd class="reason">${escapeHtml(data.rejection_reason)}</dd>`;
    }
    html += "</dl>";

    if (rejected || data.status === "failed") {
      html += `<div class="retry-action"><button type="button" class="secondary" id="retry-claim-btn">${escapeHtml(t("claim.retry"))}</button></div>`;
    }
    const noteText = resolveNote(extraNote);
    if (noteText) html += `<p class="hint status-note">${escapeHtml(noteText)}</p>`;

    statusBox.innerHTML = html;
    if (emptyState) emptyState.hidden = true;
    statusBox.hidden = false;

    // 实时用时刷新
    const elapsedEl = statusBox.querySelector("[data-elapsed]");
    if (elapsedEl) {
      const ts = Number(elapsedEl.dataset.elapsed);
      elapsedTimer = setInterval(() => {
        if (!document.contains(elapsedEl)) {
          stopElapsedTimer();
          return;
        }
        elapsedEl.textContent = formatElapsed(ts);
      }, 1000);
    }

    const copyBtn = statusBox.querySelector("[data-copy]");
    if (copyBtn) {
      copyBtn.addEventListener("click", async () => {
        const text = copyBtn.dataset.copy;
        try {
          await navigator.clipboard.writeText(text);
          copyBtn.textContent = t("claim.copied");
          copyBtn.classList.add("is-copied");
        } catch {
          // 剪贴板不可用时选中哈希全文，便于手动复制
          copyBtn.textContent = t("claim.copyFailed");
          const hashEl = statusBox.querySelector(".hash-row .mono");
          if (hashEl) {
            const range = document.createRange();
            range.selectNodeContents(hashEl);
            const sel = window.getSelection();
            sel.removeAllRanges();
            sel.addRange(range);
          }
        }
        setTimeout(() => {
          copyBtn.textContent = t("claim.copy");
          copyBtn.classList.remove("is-copied");
        }, 1500);
      });
    }

    const retryBtn = statusBox.querySelector("#retry-claim-btn");
    if (retryBtn) {
      retryBtn.addEventListener("click", () => {
        if (data.asset === "ckb" || data.asset === "cwbtc") setAsset(data.asset, true);
        if (data.address && data.address !== "—") {
          addressInput.value = data.address;
          updateAddressFeedback();
        }
        if (data.asset === "ckb") {
          const radio = form.querySelector(`input[name="amount"][value="${data.amount}"]`);
          if (radio) radio.checked = true;
          setBusy(inflight);
        }
        addressInput.focus();
      });
    }

    renderRecentClaims();
  }

  /* ---------- recent claims ---------- */

  function recentItemsFromStorage() {
    const apps = readApps();
    const list = [];
    for (const key of Object.keys(apps)) {
      const rec = apps[key];
      if (!rec || typeof rec.claimId !== "number") continue;
      const parts = key.split("|");
      if (parts.length < 3) continue;
      list.push({
        id: rec.claimId,
        asset: parts[0],
        address: parts[1],
        amount: Number(parts[2]),
      });
    }
    list.sort((a, b) => b.id - a.id);
    return list.slice(0, 5);
  }

  function renderRecentClaims() {
    if (!recentSection || !recentList) return;
    const items = recentItemsFromStorage();
    // 只有至少 2 条记录时才展示历史列表，避免与当前展示的唯一申请重复
    if (items.length < 2) {
      recentSection.hidden = true;
      return;
    }
    recentSection.hidden = false;
    recentList.innerHTML = items.map((item) => {
      const assetLabel = item.asset === "ckb" ? "CKB" : "cWBTC";
      const amt = `${Number(item.amount).toLocaleString("en-US")} ${assetLabel}`;
      const cached = recentStatusCache.get(item.id);
      const stateKey = cached
        ? (cached.batch_status === "rejected" ? "rejected" : cached.status)
        : "";
      const stLabel = cached
        ? (cached.batch_status === "rejected" ? statusLabel("failed") : statusLabel(cached.status))
        : "";
      const activeCls = item.id === activeClaimId ? " is-active" : "";
      return (
        `<li><button type="button" class="recent-item${activeCls}" data-recent-id="${item.id}">` +
        `<span class="recent-left"><span class="recent-id">#${item.id}</span>` +
        `<span class="recent-amount">${escapeHtml(amt)}</span></span>` +
        (stLabel ? `<span class="recent-status" data-state="${escapeHtml(stateKey)}">${escapeHtml(stLabel)}</span>` : "") +
        `</button></li>`
      );
    }).join("");

    recentList.querySelectorAll("[data-recent-id]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const id = Number(btn.dataset.recentId);
        if (!Number.isFinite(id) || id === activeClaimId) return;
        history.replaceState(null, "", `${location.search}#claim=${id}`);
        startPolling(id);
      });
    });
  }

  /* ---------- polling ----------
   *
   * 代际守卫：每个被跟踪的申请持有代际号 gen；只有 gen === pollGen 的查询
   * 响应可以更新 UI 并安排下一轮。startPolling（新提交或刷新恢复）自增
   * pollGen，使旧申请的迟到响应整体失效。 */

  function schedulePoll(id, gen) {
    if (pollTimer !== null) clearTimeout(pollTimer);
    pollTimer = setTimeout(() => {
      pollTimer = null;
      poll(id, gen);
    }, POLL_MS);
  }

  async function poll(id, gen) {
    if (gen !== pollGen) return; // 已被更新的跟踪取代
    let res;
    try {
      res = await fetch(`/api/claims/${id}`, { headers: { accept: "application/json" } });
    } catch {
      if (gen !== pollGen) return;
      renderClaimNote(id, { key: "note.networkRetry" });
      schedulePoll(id, gen);
      return;
    }
    if (gen !== pollGen) return;
    if (res.status === 404) {
      renderClaimNote(id, { key: "note.notFound" });
      return;
    }
    if (!res.ok) {
      renderClaimNote(id, { key: "note.httpRetry", vars: { status: res.status } });
      schedulePoll(id, gen);
      return;
    }
    const data = await res.json();
    if (gen !== pollGen) return;
    renderClaim(data);
    if (data.batch_status === "rejected" || TERMINAL.has(data.status)) {
      return; // 终态：停止轮询
    }
    schedulePoll(id, gen);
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
    pollGen += 1; // 使旧申请的迟到响应失效
    const gen = pollGen;
    renderClaimNote(id, { key: "note.checking" });
    poll(id, gen);
  }

  /* ---------- submit ---------- */

  // 基本输入检查（服务端校验为准）：非空、Pudge 前缀、bech32 字符集。
  function basicAddressCheck(address) {
    if (!address) return "err.emptyAddress";
    if (address.length > 120) return "err.tooLongAddress";
    if (!/^ckt1[02-9ac-hj-np-z]+$/.test(address)) {
      return "err.invalidAddress";
    }
    return null;
  }

  async function submit() {
    clearError();
    if (!isAssetAvailable(currentAsset)) {
      showError("cwbtc.unavailable");
      return;
    }
    const address = addressInput.value.trim();
    const problemKey = basicAddressCheck(address);
    if (problemKey) {
      showError(problemKey);
      addressInput.focus();
      return;
    }
    if (inflight) return; // in-flight 防重入：连续点击/重复提交只发一次 POST

    // 提交快照：本次 POST 的归属凭据。等待响应期间用户切 Tab、改地址或
    // 改金额，都不影响受理结果记到这组参数名下。
    const snapshot = currentParams();
    const requestId = requestIdForParams(snapshot);
    // 受理成功前的整个窗口都不可重入：inflight 覆盖响应体解析与受理
    // 记录，慢响应体（headers 已返回、body 未读完）期间同样挡住重复提交。
    inflight = true;
    setBusy(true);
    try {
      const res = await fetch("/api/claims", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          accept: "application/json",
        },
        body: JSON.stringify({
          asset: snapshot.asset,
          address: snapshot.address,
          amount: snapshot.amount,
          request_id: requestId,
        }),
      });
      if (!res.ok) {
        let detail = `HTTP ${res.status}`;
        try {
          const body = await res.json();
          if (body && body.detail) detail = body.detail;
          else if (body && body.error) detail = body.error;
        } catch { /* 保留 HTTP 状态说明 */ }
        if (res.status === 429) {
          showError("err.rateLimit", { detail });
        } else if (res.status === 409) {
          showError("err.conflict", { detail });
        } else if (res.status === 400) {
          showError("err.badRequest", { detail });
        } else {
          showError("err.serverError", { status: res.status });
        }
        return;
      }
      const data = await res.json().catch(() => null);
      if (!data || typeof data.id !== "number") {
        showError("err.badResponse");
        return;
      }
      // 受理成功：把申请 ID 记到提交快照的参数名下，刷新后可经 URL hash
      // 或本机存储恢复查询。保留当前查询参数（?asset= 深链）。
      recordClaimId(snapshot, data.id);
      history.replaceState(null, "", `${location.search}#claim=${data.id}`);
      startPolling(data.id);

      // 窄屏下自动滚动到状态区，尊重 reduced-motion
      if (window.matchMedia("(max-width: 1023px)").matches) {
        const rail = $(".status-rail");
        if (rail && typeof rail.scrollIntoView === "function") {
          const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
          rail.scrollIntoView({ block: "start", behavior: reduced ? "auto" : "smooth" });
        }
      }
    } catch {
      showError("err.network");
    } finally {
      inflight = false;
      setBusy(false);
    }
  }

  form.addEventListener("submit", (e) => {
    e.preventDefault();
    submit();
  });

  /* ---------- init: language + deep link + restore ---------- */

  if (currentLang !== "zh") {
    applyLanguage(currentLang, false);
  }

  const queryAsset = new URLSearchParams(location.search).get("asset");
  const deepLinked = queryAsset === "cwbtc" || queryAsset === "ckb";
  if (deepLinked) {
    setAsset(queryAsset, false);
  } else {
    setBusy(false);
  }

  // 刷新后恢复：以“最近实际受理的申请 ID”为准（本机记录中最大的
  // claimId）；无记录（含存储不可用）时退回 URL hash。申请数据以服务端
  // 为准回填表单，再开始轮询。
  const hashMatch = location.hash.match(/^#claim=(\d+)$/);
  const restoreId = (() => {
    const apps = readApps();
    let last = null;
    for (const key of Object.keys(apps)) {
      const id = apps[key].claimId;
      if (typeof id === "number" && (last === null || id > last)) last = id;
    }
    if (last !== null) return last;
    return hashMatch ? Number(hashMatch[1]) : null;
  })();

  if (restoreId !== null) {
    renderClaimNote(restoreId, { key: "note.restored" });
    // 捕获恢复代际：与 startPolling/poll 同一代际约束。此后任何新提交
    // 都会自增 pollGen，本恢复的迟到响应一律不得回填表单、覆盖 UI 或
    // 为旧 ID 续排轮询。
    const gen = pollGen;
    (async () => {
      let res;
      try {
        res = await fetch(`/api/claims/${restoreId}`);
      } catch {
        if (gen !== pollGen) return;
        poll(restoreId, gen); // 网络失败：沿用 poll 的重试语义
        return;
      }
      if (gen !== pollGen) return;
      if (res.ok) {
        const data = await res.json().catch(() => null);
        if (gen !== pollGen || !data) return;
        // 以服务端记录回填表单：资产 Tab、地址、金额。显式 ?asset= 深链
        // 优先：只展示状态，不改动用户选定的资产 Tab。
        if (!deepLinked) {
          addressInput.value = data.address;
          updateAddressFeedback();
          if (data.asset === "ckb" || data.asset === "cwbtc") {
            setAsset(data.asset, false);
          }
          if (data.asset === "ckb") {
            const radio = form.querySelector(`input[name="amount"][value="${data.amount}"]`);
            if (radio) radio.checked = true;
            setBusy(inflight);
          }
        }
        renderClaim(data);
        if (data.batch_status !== "rejected" && !TERMINAL.has(data.status)) {
          schedulePoll(restoreId, gen);
        }
        return;
      }
      // 非 2xx（404 / 暂时失败）：交给 poll 的既有分支处理
      poll(restoreId, gen);
    })();
  }
})();
