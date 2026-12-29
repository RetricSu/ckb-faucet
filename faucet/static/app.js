/* CKB 测试网水龙头领取页
 *
 * 同源调用 POST /api/claims、GET /api/claims/{id}、GET /api/config、GET /healthz。
 * 浏览器只做基本输入检查，地址/额度以服务端校验为准。
 *
 * 每次主动发起的领取生成新的 request_id。只有重试一次结果未知的提交
 * 才复用该次提交的参数和 request_id。
 */
(() => {
  "use strict";

  const POLL_MS = 1500;
  const CONTACT_GITHUB_URL = "https://github.com/ckb-devrel/ckb-faucet/issues";
  const HISTORY_PAGE_SIZE = 20;
  const HISTORY_REFRESH_MS = 20000;
  const ARCHIVE_AFTER_SEC = 600; // 已完结申请超过 10 分钟后下次访问自动归档到顶部记录
  const STORE_KEY = "faucet.claimPage.v1";
  const PENDING_STORE_KEY = "faucet.pendingSubmissions.v1";
  const LANG_STORE_KEY = "faucet.lang.v1";
  const MAX_TRACKED_APPS = 8; // 每组参数保留最近一次受理的申请
  const COPY_ICON_SVG =
    `<svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">` +
    `<rect x="5.5" y="5.5" width="8" height="8" rx="1.5"/>` +
    `<path d="M10.5 5.5V3.5A1.5 1.5 0 0 0 9 2H3.5A1.5 1.5 0 0 0 2 3.5V9a1.5 1.5 0 0 0 1.5 1.5h2"/>` +
    `</svg>`;
  const CHECK_ICON_SVG =
    `<svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">` +
    `<path d="M3.2 8.4 6.4 11.6 12.8 4.8"/>` +
    `</svg>`;
  const CLOSE_ICON_SVG =
    `<svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" aria-hidden="true">` +
    `<path d="M4 4l8 8M12 4l-8 8"/>` +
    `</svg>`;
  const EXTERNAL_LINK_ICON_SVG =
    `<svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">` +
    `<path d="M12 9v3.5a1.5 1.5 0 0 1-1.5 1.5h-7A1.5 1.5 0 0 1 2 12.5v-7A1.5 1.5 0 0 1 3.5 4H7"/>` +
    `<path d="M9.5 2H14v4.5M7 9l7-7"/>` +
    `</svg>`;

  const I18N = {
    zh: {
      "title.real": "CKB 测试网水龙头",
      "title.mock": "CKB 测试网水龙头 · 本地演示",
      "brand.aria": "Nervos Faucet 首页",
      "mode.testnetLabel": "CKB 测试网",
      "mode.pudgeSr": "（测试网实模式）",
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
      "masthead.taglineDual": "为 CKB 测试网地址发放 CKB 与 cWBTC，通常 1 分钟内确认上链。",
      "masthead.taglineCkbOnly": "为 CKB 测试网地址发放 CKB，通常 1 分钟内确认上链。",
      "masthead.taglineMock": "本地模拟环境 · 在同一页面体验 CKB 与 cWBTC 领取流程",
      "claim.sectionAria": "领取资产",
      "claim.selectAsset": "选择资产",
      "tab.ckbSub": "原生代币",
      "tab.cwbtcSub": "跨链 BTC 资产",
      "tab.unavailable": "暂未开放",
      "form.addressLabel": "收款地址",
      "form.addressTag": "CKB 测试网",
      "form.addressPlaceholderCkb": "ckt1…（CKB 测试网地址）",
      "form.addressPlaceholderCwbtc": "ckt1…（标准 secp256k1 测试网地址）",
      "form.paste": "粘贴",
      "form.amountLegend": "领取数量",
      "ckb.quotaHint": "CKB 额度规则：300,000 CKB / 地址 / 月 · 600,000 CKB / IP / 24 小时",
      "cwbtc.fixedTag": "固定数量",
      "cwbtc.quotaHint": "cWBTC 额度规则：每地址 10 分钟 1 笔 · 24 小时 3 笔",
      "cwbtc.guide": "Fiber cWBTC 使用指南",
      "cwbtc.unavailable": "当前仅开放 CKB 领取，cWBTC 暂未开放。",
      "submit.cwbtc": "领取 100 cWBTC",
      "submit.ckb": "领取 {amount} CKB",
      "submit.again": "再次领取 {amount} {asset}",
      "submit.retry": "重试上次提交（{amount} {asset} → {address}）",
      "submit.busy": "提交中…",
      "addr.tooLong": "地址过长，请检查是否粘贴了多余内容",
      "addr.notTestnet": "这不是测试网地址（应以 ckt1 开头）",
      "addr.invalidChars": "地址包含无效字符，请使用小写 bech32/bech32m 地址",
      "addr.incomplete": "地址不完整，请输入完整的测试网地址",
      "addr.invalidFormat": "测试网地址格式或校验和无效",
      "addr.cwbtcSecp256k1": "cWBTC 仅支持标准 secp256k1 锁地址",
      "rail.aria": "申请进度与结果",
      "rail.title": "我的领取",
      "rail.hint": "本浏览器",
      "rail.emptyDesc": "提交领取申请后，这里会实时展示交易从受理到确认上链的每一步。",
      "rail.standbyDesc": "提交新申请后将在此实时追踪进度；点击上方记录可查看交易哈希与详情。",
      "step.queued": "已受理",
      "step.batched": "已组批",
      "step.broadcast": "已广播",
      "step.confirmed": "已上链",
      "steps.aria": "发放进度",
      "status.aria": "申请状态",
      "status.queued": "等待组批",
      "status.batched": "已组批",
      "status.broadcastReal": "已广播（测试网交易池）",
      "status.broadcastMock": "已广播",
      "status.confirmedReal": "已上链",
      "status.confirmedMock": "已上链（本地模拟）",
      "status.failed": "发放失败",
      "status.checking": "查询中",
      "claim.currentHeading": "当前领取 #{id}",
      "claim.detailHeading": "申请详情 #{id}",
      "claim.collapseAria": "收起申请详情",
      "claim.amount": "金额",
      "claim.address": "收款地址",
      "claim.txHash": "交易哈希",
      "claim.reason": "原因",
      "claim.copyTooltip": "复制交易哈希",
      "claim.copyAddrTooltip": "复制地址",
      "claim.copiedTooltip": "✓ 已复制到剪贴板",
      "claim.viewExplorer": "在区块浏览器查看",
      "claim.copyFailed": "复制失败",
      "claim.hashHintReal": "链上交易，可在区块浏览器核对。",
      "claim.hashHintBroadcast": "交易已广播至测试网交易池，等待打包确认。",
      "claim.hashHintMock": "本地模拟哈希，仅可复制核对，无链上链接。",
      "claim.hashHintNoConfig": "交易哈希已记录，服务配置恢复后可查看链上链接。",
      "claim.retry": "重新提交",
      "elapsed.sec": "已用时 {s}s",
      "elapsed.minSec": "已用时 {m}m {s}s",
      "recent.aria": "本浏览器领取记录",
      "note.checking": "正在查询申请状态…",
      "note.restored": "已恢复上次提交的申请，继续查询状态…",
      "note.deduped": "已恢复申请 #{id}，本次未创建新申请。",
      "note.networkRetry": "网络暂时不可用，自动重试中…",
      "note.notFound": "未找到该申请记录。",
      "note.httpRetry": "查询暂时失败，自动重试中…",
      "err.emptyAddress": "请输入收款地址。",
      "err.tooLongAddress": "地址过长，请检查输入。",
      "err.invalidAddress": "地址格式不正确：需要测试网地址（以 ckt1 开头的小写 bech32/bech32m）。",
      "err.cwbtcSecp256k1": "cWBTC 仅支持标准 secp256k1 锁地址。",
      "err.rateLimit": "{detail}",
      "err.rateLimitContact": "因项目测试需要更多 CKB 或更高额度？可联系维护团队申请：",
      "err.rateLimitGithub": "提交 GitHub Issue ↗",
      "err.conflict": "申请与之前记录冲突：{detail}。修改地址或数量后可重新提交。",
      "err.badRequest": "请求无效：{detail}。",
      "err.serverError": "服务暂时不可用，请稍后再试。",
      "err.badResponse": "无法确认提交结果，可重试上次提交。",
      "err.network": "网络中断，无法确认提交结果，可重试上次提交。",
      "history.title": "领取记录",
      "history.hint": "全站",
      "history.filterAria": "按资产筛选",
      "history.filterAll": "全部",
      "history.empty": "暂无领取记录",
      "history.more": "加载更多",
      "history.loading": "加载中…",
      "history.error": "无法加载领取记录，请稍后重试。",
      "history.moreError": "加载更多失败，请重试。",
      "history.colAmount": "资产 / 数量",
      "history.colAddress": "收款地址",
      "history.colStatus": "状态",
      "history.colTime": "时间",
      "history.colTx": "交易哈希",
      "history.timeJustNow": "刚刚",
      "history.timeSecAgo": "{n} 秒前",
      "history.timeMinAgo": "{n} 分钟前",
      "history.timeHourAgo": "{n} 小时前",
      "faq.title": "常见问题",
      "faq.q1": "提交后多久能到账？",
      "faq.a1": "水龙头会按批次打包并广播交易，正常情况下约 30 秒至 1 分钟内即可在 CKB 测试网确认上链。",
      "faq.q2": "再次领取和重试有什么区别？",
      "faq.a2": "每次领取都会提交新的申请，受理后占用额度。如果提交结果未知，点击「重试上次提交」可恢复原申请，不会重复扣除额度。",
      "faq.q3": "支持哪些格式的收款地址？",
      "faq.a3": "仅支持 CKB 测试网地址（以 <code>ckt1</code> 开头）。同一私钥对应的旧版短地址与 CKB2021 全地址会被视为同一收款人共享额度；cWBTC 仅支持标准 secp256k1 锁地址。",
      "faq.q4": "cWBTC 是什么，如何使用？",
      "faq.a4": 'cWBTC 是 CKB 测试网上的 xUDT 跨链 BTC 测试资产，可用于 Fiber 支付通道等场景。领取需使用标准 secp256k1 测试网地址（<code>ckt1…</code>），可通过 Fiber 节点、<code>ckb-cli</code> 或 Neuron 钱包生成（暂不支持 JoyID 与 Omnilock 地址）。详情可查阅 <a href="https://www.fiber.world/docs/build/cwbtc-payment" target="_blank" rel="noopener">Fiber cWBTC 使用指南 ↗</a>。',
      "faq.q5": "刷新页面后申请进度会丢失吗？",
      "faq.a5": "不会。当前浏览器会自动记住最近的申请记录，刷新或重新打开页面后可继续查看确认进度与交易哈希。",
      "faq.q6": "项目测试需要更多额度怎么办？",
      "faq.a6": '若每月 300,000 CKB 或 IP 限额无法满足项目测试需求，请通过 <a href="https://github.com/ckb-devrel/ckb-faucet/issues" target="_blank" rel="noopener">GitHub Issue ↗</a> 联系维护团队，并附上收款地址与项目用途。',
      "footer.disclaimer": "测试网资产无真实价值 · 仅供开发测试使用",
      "footer.healthPrefix": "服务状态",
      "footer.healthOk": "正常",
      "footer.healthError": "异常",
    },
    en: {
      "title.real": "CKB Testnet Faucet",
      "title.mock": "CKB Testnet Faucet · Local Demo",
      "brand.aria": "Nervos Faucet Home",
      "mode.testnetLabel": "CKB Testnet",
      "mode.pudgeSr": " (Testnet live mode)",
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
      "masthead.taglineDual": "Claim CKB and cWBTC for CKB Testnet addresses, typically confirmed on-chain within 1 minute.",
      "masthead.taglineCkbOnly": "Claim CKB for CKB Testnet addresses, typically confirmed on-chain within 1 minute.",
      "masthead.taglineMock": "Local mock environment · Try the CKB and cWBTC claim flow on one page",
      "claim.sectionAria": "Claim assets",
      "claim.selectAsset": "Select Asset",
      "tab.ckbSub": "Native Token",
      "tab.cwbtcSub": "Bridged BTC",
      "tab.unavailable": "Unavailable",
      "form.addressLabel": "Recipient Address",
      "form.addressTag": "CKB Testnet",
      "form.addressPlaceholderCkb": "ckt1… (CKB Testnet address)",
      "form.addressPlaceholderCwbtc": "ckt1… (standard secp256k1 Testnet address)",
      "form.paste": "Paste",
      "form.amountLegend": "Amount",
      "ckb.quotaHint": "CKB Quota Rules: 300,000 CKB / address / month · 600,000 CKB / IP / 24h",
      "cwbtc.fixedTag": "Fixed",
      "cwbtc.quotaHint": "cWBTC Quota Rules: 1 claim / 10 min · 3 claims / 24h per address",
      "cwbtc.guide": "Fiber cWBTC Guide",
      "cwbtc.unavailable": "Only CKB claims are currently enabled; cWBTC is temporarily unavailable.",
      "submit.cwbtc": "Claim 100 cWBTC",
      "submit.ckb": "Claim {amount} CKB",
      "submit.again": "Claim {amount} {asset} again",
      "submit.retry": "Retry previous submission ({amount} {asset} → {address})",
      "submit.busy": "Submitting…",
      "addr.tooLong": "Address is too long. Check for extra pasted text.",
      "addr.notTestnet": "Not a Testnet address (must start with ckt1)",
      "addr.invalidChars": "Invalid characters. Use a lowercase bech32/bech32m address.",
      "addr.incomplete": "Address is incomplete. Enter the full Testnet address.",
      "addr.invalidFormat": "Invalid Testnet address format or checksum",
      "addr.cwbtcSecp256k1": "cWBTC requires a standard secp256k1 lock address",
      "rail.aria": "Claim progress and status",
      "rail.title": "My Claims",
      "rail.hint": "This Browser",
      "rail.emptyDesc": "Submit a claim to track every step from intake to on-chain confirmation in real time.",
      "rail.standbyDesc": "Submit a new claim to track progress live, or select a record above to view details.",
      "step.queued": "Queued",
      "step.batched": "Batched",
      "step.broadcast": "Broadcast",
      "step.confirmed": "Confirmed",
      "steps.aria": "Fulfillment progress",
      "status.aria": "Claim status",
      "status.queued": "Queued",
      "status.batched": "Batched",
      "status.broadcastReal": "Broadcast (Testnet mempool)",
      "status.broadcastMock": "Broadcast",
      "status.confirmedReal": "Confirmed",
      "status.confirmedMock": "Confirmed (Local Mock)",
      "status.failed": "Failed",
      "status.checking": "Checking",
      "claim.currentHeading": "Current Claim #{id}",
      "claim.detailHeading": "Claim Details #{id}",
      "claim.collapseAria": "Hide claim details",
      "claim.amount": "Amount",
      "claim.address": "Address",
      "claim.txHash": "Tx Hash",
      "claim.reason": "Reason",
      "claim.copyTooltip": "Copy Tx Hash",
      "claim.copyAddrTooltip": "Copy Address",
      "claim.copiedTooltip": "✓ Copied to clipboard",
      "claim.viewExplorer": "View in Explorer",
      "claim.copyFailed": "Copy failed",
      "claim.hashHintReal": "On-chain transaction, verifiable in explorer.",
      "claim.hashHintBroadcast": "Broadcast to Testnet mempool, awaiting confirmation.",
      "claim.hashHintMock": "Local mock hash for verification only; no explorer link.",
      "claim.hashHintNoConfig": "Tx hash recorded. Explorer link will appear once service config is restored.",
      "claim.retry": "Submit Again",
      "elapsed.sec": "Elapsed {s}s",
      "elapsed.minSec": "Elapsed {m}m {s}s",
      "recent.aria": "Claims from this browser",
      "note.checking": "Checking claim status…",
      "note.restored": "Restored your previous claim. Checking status…",
      "note.deduped": "Restored claim #{id}. No new claim was created.",
      "note.networkRetry": "Network unavailable. Retrying automatically…",
      "note.notFound": "Claim record not found.",
      "note.httpRetry": "Status check failed. Retrying…",
      "err.emptyAddress": "Please enter a recipient address.",
      "err.tooLongAddress": "Address is too long. Please check your input.",
      "err.invalidAddress": "Invalid address format: expected a Testnet address (lowercase bech32/bech32m starting with ckt1).",
      "err.cwbtcSecp256k1": "cWBTC requires a standard secp256k1 lock address.",
      "err.rateLimit": "{detail}",
      "err.rateLimitContact": "Need more CKB or a higher quota for your project? Contact the maintainers:",
      "err.rateLimitGithub": "Open a GitHub Issue ↗",
      "err.conflict": "Request conflicts with an existing claim: {detail}. Change address or amount to retry.",
      "err.badRequest": "Invalid request: {detail}.",
      "err.serverError": "Service temporarily unavailable. Please try again later.",
      "err.badResponse": "Submission status is uncertain. You can retry the previous submission.",
      "err.network": "Network error. Submission status is uncertain. You can retry the previous submission.",
      "history.title": "Claim History",
      "history.hint": "Global",
      "history.filterAria": "Filter by asset",
      "history.filterAll": "All",
      "history.empty": "No claims yet",
      "history.more": "Load more",
      "history.loading": "Loading…",
      "history.error": "Failed to load claim history. Please try again.",
      "history.moreError": "Failed to load more records. Please try again.",
      "history.colAmount": "Asset / Amount",
      "history.colAddress": "Address",
      "history.colStatus": "Status",
      "history.colTime": "Time",
      "history.colTx": "Tx Hash",
      "history.timeJustNow": "Just now",
      "history.timeSecAgo": "{n}s ago",
      "history.timeMinAgo": "{n}m ago",
      "history.timeHourAgo": "{n}h ago",
      "faq.title": "FAQ",
      "faq.q1": "How long does confirmation take?",
      "faq.a1": "The faucet batches and broadcasts transactions automatically. Confirmation on CKB Testnet typically takes 30 seconds to 1 minute.",
      "faq.q2": "What is the difference between claiming again and retrying?",
      "faq.a2": "Each new claim reserves quota when accepted. If the submission result is unknown, use Retry previous submission to recover the original claim without using quota twice.",
      "faq.q3": "Which address formats are supported?",
      "faq.a3": "Only CKB Testnet addresses (starting with <code>ckt1</code>) are supported. Legacy short and CKB2021 full addresses derived from the same lock share a quota; cWBTC requires a standard secp256k1 lock address.",
      "faq.q4": "What is cWBTC and how do I use it?",
      "faq.a4": 'cWBTC is an xUDT bridged BTC test asset on CKB Testnet, used for Fiber payment channels and testing. Because it requires a standard secp256k1 Testnet address (<code>ckt1…</code>), you can generate one using a Fiber node, <code>ckb-cli</code>, or Neuron Wallet (JoyID and Omnilock addresses are not supported). See the <a href="https://www.fiber.world/docs/build/cwbtc-payment" target="_blank" rel="noopener">Fiber cWBTC Guide ↗</a>.',
      "faq.q5": "Will I lose my claim status if I refresh the page?",
      "faq.a5": "No. This browser remembers your recent claims automatically, so you can refresh or return later to check confirmation progress and the transaction hash.",
      "faq.q6": "Need more quota for my project?",
      "faq.a6": 'If the 300,000 CKB monthly address limit or IP quota is not enough for your project, open a <a href="https://github.com/ckb-devrel/ckb-faucet/issues" target="_blank" rel="noopener">GitHub Issue ↗</a> for the maintainers with your address and use case.',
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

  function shortStatusLabel(status) {
    if (status === "queued") return t("status.queued");
    if (status === "batched") return t("step.batched");
    if (status === "broadcast") return t("step.broadcast");
    if (status === "confirmed") return t("step.confirmed");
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
  const tabs = [...document.querySelectorAll('.tabs [role="tab"]')];
  const panel = $("#claim-panel");
  const form = $("#claim-form");
  const addressInput = $("#address");
  const addressFeedback = $("#address-feedback");
  const inputWrap = addressInput ? addressInput.closest(".input-wrap") : null;
  const pasteBtn = $("#paste-btn");
  const amountCkb = $("#amount-ckb");
  const amountCwbtc = $("#amount-cwbtc");
  const submitBtn = $("#submit");
  const retrySubmissionBtn = $("#retry-submission");
  const errorBox = $("#error");
  const statusBox = $("#status");
  const emptyState = $("#status-empty");
  const emptyDesc = $("#empty-desc");
  const railHint = $("#rail-hint");
  const recentSection = $("#recent-claims");
  const recentList = $("#recent-list");
  const modeBanner = $("#mode-banner");
  const modeBannerText = $("#mode-banner-text");
  const configRetryBtn = $("#config-retry");
  const navExplorer = $("#nav-explorer");
  const mobileNavExplorer = $("#mobile-nav-explorer");
  const langButtons = [...document.querySelectorAll("[data-lang]")];
  const historyFilterBtns = [...document.querySelectorAll("[data-history-asset]")];
  const historyTableWrap = $("#history-table-wrap");
  const historyList = $("#history-list");
  const historyEmpty = $("#history-empty");
  const historyErrorBox = $("#history-error");
  const historyErrorText = $("#history-error-text");
  const historyRetryBtn = $("#history-retry");
  const historyFooter = $("#history-footer");
  const historyMoreBtn = $("#history-more");
  const historyMoreError = $("#history-more-error");

  let historyItems = [];
  let historyNextBefore = null;
  let historyAsset = "";
  let historyLoading = false;
  let historyLoaded = false;
  let historyErrorState = null; // null | "initial" | "more"
  let historyGen = 0;

  let currentAsset = "ckb";
  let pollTimer = null;
  let elapsedTimer = null;
  let pollGen = 0; // 查询代际：只有最新一代可更新 UI 并安排下一轮
  let inflight = false; // 提交防重入
  let lastRendered = null; // 最近一次渲染输入，供迟到的服务模式配置补齐链接
  let lastError = null; // 最近一次错误文案键，供语言切换重绘
  let activeClaimId = null;
  let activeViewMode = "current"; // "current" | "detail"
  let latestSessionClaimId = null;
  let pendingSubmissions = [];
  try {
    const saved = JSON.parse(sessionStorage.getItem(PENDING_STORE_KEY) || "[]");
    if (Array.isArray(saved)) pendingSubmissions = saved;
  } catch {
    /* 存储不可用时保留当前页面的重试入口 */
  }
  let restoredSubmissionPoll = null;
  const recentSyncAttempted = new Set();
  const recentStatusCache = new Map(); // claimId -> { status, batch_status, created_at, tx_hash }
  const recentDataCache = new Map(); // claimId -> full claim payload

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
      if (historyLoaded) renderHistory();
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

    setModePill("pudge-real", t("mode.testnetLabel"), t("mode.pudgeSr"));
    setBusy(inflight);
    // 若申请先于 /api/config 返回，补齐实模式文案与区块浏览器链接。
    if (lastRendered) renderClaim(lastRendered.data, lastRendered.extraNote);
    if (historyLoaded) renderHistory();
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
      setModePill("pudge-real", t("mode.testnetLabel"), t("mode.pudgeSr"));
      if (service.configError && modeBannerText) {
        modeBannerText.textContent = t("banner.configError");
      }
      setBusy(inflight);
      if (lastRendered) renderClaim(lastRendered.data, lastRendered.extraNote);
    }
    updateAddressPlaceholder();
    updateAddressFeedback();
    renderRecentClaims();
    renderHistory();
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
          if (!historyLoaded && !historyLoading) {
            loadHistoryInitial();
          }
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
        if (!historyLoaded && !historyLoading) {
          loadHistoryInitial();
        }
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

  // localStorage 不可用时，在当前页面保留领取记录。
  const cache = { apps: {}, history: [] };

  function readStore() {
    try {
      const raw = localStorage.getItem(STORE_KEY);
      const parsed = raw ? JSON.parse(raw) : null;
      if (parsed && typeof parsed === "object") {
        if (parsed.apps && typeof parsed.apps === "object") {
          cache.apps = parsed.apps;
        }
        if (Array.isArray(parsed.history)) {
          cache.history = parsed.history;
        }
      }
    } catch {
      /* 存储不可用时沿用内存缓存 */
    }
    return cache;
  }

  function writeStore(apps, history) {
    cache.apps = apps;
    cache.history = history;
    try {
      localStorage.setItem(STORE_KEY, JSON.stringify({ apps, history }));
    } catch {
      /* 仅内存生效 */
    }
  }

  function readApps() {
    return readStore().apps;
  }

  function writeApps(apps) {
    writeStore(apps, readStore().history);
  }

  /* ---------- request_id ---------- */

  // 按资产、地址和金额找到这组参数最近一次提交。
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

  function hasStoredClaimId(id) {
    if (findAppByClaimId(id)) return true;
    return readStore().history.some((item) => item && item.id === id);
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

  function storePendingSubmissions(submissions) {
    pendingSubmissions = submissions;
    try {
      sessionStorage.setItem(PENDING_STORE_KEY, JSON.stringify(submissions));
    } catch {
      /* 仍可在当前页面重试 */
    }
  }

  // 受理成功：把申请 ID 记到提交快照的参数名下（不是当前表单值），并写入 history，
  // 供刷新后恢复查询及跨轮次展示本浏览器记录。
  function recordClaimId(params, claimId) {
    const store = readStore();
    const apps = Object.assign({}, store.apps);
    const key = appKey(params);
    const keys = Object.keys(apps);
    if (!apps[key] && keys.length >= MAX_TRACKED_APPS) {
      const evictKey = keys.find((k) => typeof apps[k]?.claimId !== "number") || keys[0];
      delete apps[evictKey];
    }
    const prev = apps[key];
    if (!prev?.claimId || prev.claimId < claimId) apps[key] = { claimId };
    const history = upsertHistoryRecord(store.history, {
      id: claimId,
      asset: params.asset,
      address: params.address,
      amount: Number(params.amount),
      status: "",
      batchStatus: null,
      createdAt: null,
    });
    writeStore(apps, history);
  }

  function upsertHistoryRecord(history, entry) {
    const list = Array.isArray(history) ? history.filter((item) => item && typeof item.id === "number") : [];
    const idx = list.findIndex((item) => item.id === entry.id);
    if (idx >= 0) {
      const prev = list[idx];
      list[idx] = {
        id: entry.id,
        asset: entry.asset || prev.asset,
        address: entry.address || prev.address,
        amount: Number.isFinite(entry.amount) && entry.amount > 0 ? entry.amount : prev.amount,
        status: entry.status || prev.status || "",
        batchStatus: entry.batchStatus ?? prev.batchStatus ?? null,
        createdAt: typeof entry.createdAt === "number" ? entry.createdAt : (prev.createdAt ?? null),
      };
    } else {
      list.push(entry);
    }
    list.sort((a, b) => b.id - a.id);
    return list.slice(0, MAX_TRACKED_APPS);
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

  const BECH32_CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
  const BECH32_GEN = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
  const SIGHASH_CODE_HASH = "9bd7e06f3ecf4be0f2fcd2188b23f1b9fcc88e5d4b65a8637b17723bbda3cce8";
  const SUPPORTED_HASH_TYPES = new Set([0, 1, 2, 4]);

  function bech32Polymod(values) {
    let chk = 1;
    for (const v of values) {
      const b = chk >>> 25;
      chk = ((chk & 0x1ffffff) << 5) ^ v;
      for (let i = 0; i < 5; i++) {
        if ((b >>> i) & 1) chk ^= BECH32_GEN[i];
      }
    }
    return chk >>> 0;
  }

  function bech32HrpExpand(hrp) {
    const ret = [];
    for (let i = 0; i < hrp.length; i++) ret.push(hrp.charCodeAt(i) >>> 5);
    ret.push(0);
    for (let i = 0; i < hrp.length; i++) ret.push(hrp.charCodeAt(i) & 31);
    return ret;
  }

  function convertBits5To8(data) {
    let acc = 0;
    let bits = 0;
    const out = [];
    for (const v of data) {
      if (v < 0 || v > 31) return null;
      acc = (acc << 5) | v;
      bits += 5;
      while (bits >= 8) {
        bits -= 8;
        out.push((acc >>> bits) & 0xff);
      }
    }
    if (bits >= 5 || ((acc << (8 - bits)) & 0xff) !== 0) return null;
    return out;
  }

  function bytesToHex(bytes) {
    return bytes.map((b) => b.toString(16).padStart(2, "0")).join("");
  }

  // Matches faucet/src/address.rs parse_pudge_address + is_standard_sighash.
  function parseTestnetAddress(addr) {
    const pos = addr.lastIndexOf("1");
    if (pos < 1 || pos + 7 > addr.length) return null;
    const hrp = addr.slice(0, pos);
    if (hrp !== "ckt") return null;
    const dataStr = addr.slice(pos + 1);
    const values = [];
    for (let i = 0; i < dataStr.length; i++) {
      const idx = BECH32_CHARSET.indexOf(dataStr[i]);
      if (idx === -1) return null;
      values.push(idx);
    }
    const chk = bech32Polymod(bech32HrpExpand(hrp).concat(values));
    let variant = null;
    if (chk === 1) variant = "bech32";
    else if (chk === 0x2bc830a3) variant = "bech32m";
    else return null;

    const payload = convertBits5To8(values.slice(0, -6));
    if (!payload || payload.length === 0) return null;

    const first = payload[0];
    let codeHashHex = null;
    let hashType = null;
    let argsLen = null;

    if (variant === "bech32m" && first === 0x00) {
      if (payload.length < 34) return null;
      hashType = payload[33];
      if (!SUPPORTED_HASH_TYPES.has(hashType)) return null;
      codeHashHex = bytesToHex(payload.slice(1, 33));
      argsLen = payload.length - 34;
    } else if (variant === "bech32" && first === 0x01) {
      if (payload.length !== 22 || payload[1] !== 0x00) return null;
      codeHashHex = SIGHASH_CODE_HASH;
      hashType = 1;
      argsLen = 20;
    } else if (variant === "bech32" && (first === 0x02 || first === 0x04)) {
      if (payload.length < 33) return null;
      codeHashHex = bytesToHex(payload.slice(1, 33));
      hashType = first === 0x02 ? 0 : 1;
      argsLen = payload.length - 33;
    } else {
      return null;
    }

    const isStandardSighash =
      codeHashHex === SIGHASH_CODE_HASH && hashType === 1 && argsLen === 20;
    return { isStandardSighash };
  }

  function updateAddressFeedback() {
    if (!inflight) setBusy(false);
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
    if (!/^ckt1[02-9ac-hj-np-z]*$/.test(val)) {
      addressFeedback.textContent = t("addr.invalidChars");
      addressFeedback.className = "field-feedback is-invalid";
      addressFeedback.hidden = false;
      addressInput.setAttribute("aria-invalid", "true");
      return;
    }
    if (val.length < 40) {
      const editing = document.activeElement === addressInput;
      addressFeedback.hidden = editing;
      addressFeedback.textContent = editing ? "" : t("addr.incomplete");
      addressFeedback.classList.toggle("is-invalid", !editing);
      if (editing) addressInput.removeAttribute("aria-invalid");
      else addressInput.setAttribute("aria-invalid", "true");
      return;
    }
    const parsed = parseTestnetAddress(val);
    if (!parsed) {
      addressFeedback.textContent = t("addr.invalidFormat");
      addressFeedback.className = "field-feedback is-invalid";
      addressFeedback.hidden = false;
      addressInput.setAttribute("aria-invalid", "true");
      return;
    }
    if (currentAsset === "cwbtc" && !parsed.isStandardSighash) {
      addressFeedback.textContent = t("addr.cwbtcSecp256k1");
      addressFeedback.className = "field-feedback is-invalid";
      addressFeedback.hidden = false;
      addressInput.setAttribute("aria-invalid", "true");
      return;
    }
    addressFeedback.hidden = true;
    addressFeedback.textContent = "";
    addressFeedback.className = "field-feedback";
    addressInput.removeAttribute("aria-invalid");
  }

  addressInput.addEventListener("input", () => {
    updateAddressFeedback();
    clearError();
  });
  addressInput.addEventListener("blur", updateAddressFeedback);

  /* ---------- tabs & dynamic CTA ---------- */

  function formatSubmitLabel() {
    const p = currentParams();
    const amount = p.amount.toLocaleString("en-US");
    if (readApps()[appKey(p)]?.status === "confirmed") {
      return t("submit.again", { amount, asset: p.asset === "ckb" ? "CKB" : "cWBTC" });
    }
    if (p.asset === "cwbtc") return t("submit.cwbtc");
    return t("submit.ckb", { amount });
  }

  function isAddressValidForCurrentAsset() {
    const val = addressInput.value.trim();
    if (!val) return false;
    return basicAddressCheck(val, currentAsset) === null;
  }

  function setBusy(busy) {
    submitBtn.disabled = busy || !isAssetAvailable(currentAsset) || !isAddressValidForCurrentAsset();
    if (busy) {
      submitBtn.innerHTML = `<span class="btn-spinner" aria-hidden="true"></span><span>${escapeHtml(t("submit.busy"))}</span>`;
    } else {
      submitBtn.textContent = formatSubmitLabel();
    }
    const pending = pendingSubmissions.at(-1);
    retrySubmissionBtn.hidden = busy || !pending;
    retrySubmissionBtn.disabled = busy || !pending || !isAssetAvailable(pending.asset);
    if (pending) {
      retrySubmissionBtn.textContent = t("submit.retry", {
        amount: pending.amount.toLocaleString("en-US"),
        asset: pending.asset === "ckb" ? "CKB" : "cWBTC",
        address: pending.address,
      });
    }
  }

  form.querySelectorAll('input[name="amount"]').forEach((radio) => {
    radio.addEventListener("change", () => {
      if (!inflight) setBusy(false);
    });
  });

  function updateAddressPlaceholder() {
    if (!addressInput) return;
    addressInput.placeholder =
      currentAsset === "cwbtc"
        ? t("form.addressPlaceholderCwbtc")
        : t("form.addressPlaceholderCkb");
  }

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
    clearError();
    updateAddressPlaceholder();
    updateAddressFeedback();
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
    const messageVars = key === "err.rateLimit" ? { detail: formatRateLimitDetail(vars.detail) } : vars;
    const message = escapeHtml(t(key, messageVars));
    let body = `<span>${message}</span>`;
    if (key === "err.rateLimit") {
      body += `<span class="error-contact">` +
        `<span>${escapeHtml(t("err.rateLimitContact"))}</span>` +
        `<a href="${CONTACT_GITHUB_URL}" target="_blank" rel="noopener">${escapeHtml(t("err.rateLimitGithub"))}</a>` +
        `</span>`;
    }
    errorBox.innerHTML = `${ERROR_SVG}<div class="error-body">${body}</div>`;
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
      if (i === 0 && createdStr) {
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

  function updateStoredClaimMeta(claimId, data) {
    if (!data || typeof claimId !== "number") return;
    const status = data.status || "";
    const batchStatus = data.batch_status ?? null;
    const createdAt = typeof data.created_at === "number" && Number.isFinite(data.created_at)
      ? data.created_at
      : null;
    recentStatusCache.set(claimId, {
      status,
      batch_status: batchStatus,
      created_at: createdAt,
      tx_hash: data.tx_hash || null,
    });
    if (status) {
      recentDataCache.set(claimId, Object.assign({}, data));
    }
    const store = readStore();
    const key = findAppByClaimId(claimId);
    const inHistory = store.history.some((item) => item && item.id === claimId);
    if (!key && !inHistory) return;

    const nextApps = Object.assign({}, store.apps);
    if (key) {
      const prev = nextApps[key] || {};
      nextApps[key] = Object.assign({}, prev, {
        status: status || prev.status || "",
        batchStatus: batchStatus ?? prev.batchStatus ?? null,
        createdAt: createdAt ?? prev.createdAt ?? null,
      });
    }
    const nextHistory = upsertHistoryRecord(store.history, {
      id: claimId,
      asset: data.asset,
      address: data.address,
      amount: Number(data.amount),
      status,
      batchStatus,
      createdAt,
    });
    writeStore(nextApps, nextHistory);
    if (!inflight && key === appKey(currentParams())) setBusy(false);
  }

  function isClaimArchived(status, batchStatus, createdAt) {
    const isTerm = batchStatus === "rejected" || TERMINAL.has(status);
    if (!isTerm) return false;
    if (typeof createdAt !== "number" || !Number.isFinite(createdAt)) return false;
    return Math.floor(Date.now() / 1000) - createdAt > ARCHIVE_AFTER_SEC;
  }

  function shouldArchiveOnInit(status, batchStatus, createdAt, hasClaimHash) {
    const isTerm = batchStatus === "rejected" || TERMINAL.has(status);
    if (!isTerm) return false;
    if (!hasClaimHash) return true;
    return isClaimArchived(status, batchStatus, createdAt);
  }

  function formatRecentTime(epochSec) {
    if (typeof epochSec !== "number" || !Number.isFinite(epochSec)) return "";
    const d = new Date(epochSec * 1000);
    if (Number.isNaN(d.getTime())) return "";
    const now = new Date();
    const pad = (n) => String(n).padStart(2, "0");
    if (
      d.getFullYear() === now.getFullYear() &&
      d.getMonth() === now.getMonth() &&
      d.getDate() === now.getDate()
    ) {
      return `${pad(d.getHours())}:${pad(d.getMinutes())}`;
    }
    return `${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
  }

  function renderClaim(data, extraNote) {
    lastRendered = { data, extraNote };
    activeClaimId = data.id;
    stopElapsedTimer();

    const rejected = data.batch_status === "rejected";
    const stateKey = rejected ? "rejected" : data.status;
    const hasStatus = Boolean(data.status);
    const isTerminal = rejected || TERMINAL.has(data.status);
    const label = !hasStatus
      ? t("status.checking")
      : rejected
        ? statusLabel("failed")
        : statusLabel(data.status);

    if (hasStatus) {
      updateStoredClaimMeta(data.id, data);
    }

    const useCurrentHeading =
      !isTerminal ||
      (activeViewMode === "current" && (latestSessionClaimId === null || data.id === latestSessionClaimId));
    const headingKey = useCurrentHeading ? "claim.currentHeading" : "claim.detailHeading";
    const headingHtml = escapeHtml(t(headingKey, { id: data.id }))
      .replace(`#${data.id}`, `<span class="mono">#${data.id}</span>`);
    const canCollapse = isTerminal && recentItemsFromStorage().length > 0;

    const isCkb = data.asset === "ckb";
    const assetLabel = isCkb ? "CKB" : "cWBTC";
    const assetIconCls = isCkb ? "is-ckb" : "is-cwbtc";
    const assetIconSvg = isCkb ? CKB_MINI_SVG : CWBTC_MINI_SVG;
    const shortAddr = data.address ? truncateMiddle(String(data.address), 10, 8) : "—";
    let hashHint = null;

    let html = `<div class="status-top"><h2>${headingHtml}</h2>` +
      `<div class="status-top-right">` +
      `<span class="state" data-state="${escapeHtml(hasStatus ? stateKey : "pending")}">${escapeHtml(label)}</span>` +
      (canCollapse
        ? `<button type="button" class="status-close" id="close-status-btn" title="${escapeHtml(t("claim.collapseAria"))}" aria-label="${escapeHtml(t("claim.collapseAria"))}">${CLOSE_ICON_SVG}</button>`
        : "") +
      `</div></div>`;
    html += renderSteps(stateKey, hasStatus, data.created_at);
    html += `<dl class="claim-meta-card">`;
    html += `<div class="claim-meta-row">` +
      `<dt>${escapeHtml(t("claim.amount"))}</dt>` +
      `<dd class="claim-meta-amount"><span class="history-asset-icon ${assetIconCls}">${assetIconSvg}</span><strong>${Number(data.amount).toLocaleString("en-US")} ${assetLabel}</strong></dd>` +
      `</div>`;
    html += `<div class="claim-meta-row">` +
      `<dt>${escapeHtml(t("claim.address"))}</dt>` +
      `<dd class="claim-meta-value">` +
      (data.address && data.address !== "—"
        ? `<button type="button" class="inline-copy-btn" data-copy-value="${escapeHtml(data.address)}" data-tooltip="${escapeHtml(t("claim.copyAddrTooltip"))}" data-tooltip-default="${escapeHtml(t("claim.copyAddrTooltip"))}" aria-label="${escapeHtml(t("claim.copyAddrTooltip"))}: ${escapeHtml(data.address)}">` +
          `<span class="inline-copy-text">${escapeHtml(shortAddr)}</span>` +
          `<span class="inline-copy-icon" aria-hidden="true">${COPY_ICON_SVG}</span>` +
          `</button>`
        : `<span class="mono">—</span>`) +
      `</dd></div>`;
    if (data.tx_hash && !rejected && data.status !== "failed") {
      const link = service.explorer
        ? `${service.explorer}/transaction/${encodeURIComponent(data.tx_hash)}`
        : null;
      hashHint = link
        ? (data.status === "confirmed" ? t("claim.hashHintReal") : t("claim.hashHintBroadcast"))
        : service.mode === "mock"
          ? t("claim.hashHintMock")
          : t("claim.hashHintNoConfig");
      const shortHash = truncateMiddle(String(data.tx_hash), 10, 8);
      html += `<div class="claim-meta-row">` +
        `<dt>${escapeHtml(t("claim.txHash"))}</dt>` +
        `<dd class="claim-meta-value">` +
        `<button type="button" class="inline-copy-btn" data-copy-value="${escapeHtml(data.tx_hash)}" data-tooltip="${escapeHtml(t("claim.copyTooltip"))}" data-tooltip-default="${escapeHtml(t("claim.copyTooltip"))}" aria-label="${escapeHtml(t("claim.copyTooltip"))}: ${escapeHtml(data.tx_hash)}">` +
        `<span class="inline-copy-text">${escapeHtml(shortHash)}</span>` +
        `<span class="inline-copy-icon" aria-hidden="true">${COPY_ICON_SVG}</span>` +
        `</button>` +
        (link
          ? `<a class="explorer-icon-link" href="${escapeHtml(link)}" target="_blank" rel="noopener" data-tooltip="${escapeHtml(t("claim.viewExplorer"))}" aria-label="${escapeHtml(t("claim.viewExplorer"))}">${EXTERNAL_LINK_ICON_SVG}</a>`
          : `<span class="explorer-icon-link is-disabled" data-tooltip="${escapeHtml(hashHint)}" aria-disabled="true">${EXTERNAL_LINK_ICON_SVG}</span>`) +
        `</dd></div>`;
    }
    if (rejected && data.rejection_reason) {
      html += `<div class="claim-meta-row claim-meta-row-reason"><dt>${escapeHtml(t("claim.reason"))}</dt><dd class="reason">${escapeHtml(data.rejection_reason)}</dd></div>`;
    }
    html += "</dl>";
    if (hashHint) {
      html += `<p class="hint hash-hint">${escapeHtml(hashHint)}</p>`;
    }

    if (rejected || data.status === "failed") {
      html += `<div class="retry-action"><button type="button" class="secondary" id="retry-claim-btn">${escapeHtml(t("claim.retry"))}</button></div>`;
    }
    const noteText = resolveNote(extraNote);
    if (noteText) html += `<p class="hint status-note">${escapeHtml(noteText)}</p>`;
    if (restoredSubmissionPoll === pollGen) {
      html += `<p class="hint status-note">${escapeHtml(t("note.deduped", { id: data.id }))}</p>`;
    }

    statusBox.innerHTML = html;
    if (emptyState) emptyState.hidden = true;
    statusBox.hidden = false;

    const closeBtn = statusBox.querySelector("#close-status-btn");
    if (closeBtn) {
      closeBtn.addEventListener("click", () => collapseDetail());
    }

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

    statusBox.querySelectorAll("[data-copy-value]").forEach((copyBtn) => {
      copyBtn.addEventListener("click", () => handleInlineCopy(copyBtn));
    });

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
        if (isAssetAvailable(currentAsset) && !inflight) {
          submit();
        } else {
          addressInput.focus();
        }
      });
    }

    renderRecentClaims();
  }

  /* ---------- recent claims ---------- */

  const CHEVRON_SVG =
    '<svg class="recent-chevron" viewBox="0 0 12 12" width="12" height="12" fill="none" aria-hidden="true">' +
    '<path d="M4.5 2.5 8 6 4.5 9.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>' +
    "</svg>";

  function recentItemsFromStorage(limit = 5) {
    const store = readStore();
    const byId = new Map();
    for (const key of Object.keys(store.apps)) {
      const rec = store.apps[key];
      if (!rec || typeof rec.claimId !== "number") continue;
      const parts = key.split("|");
      if (parts.length < 3) continue;
      byId.set(rec.claimId, {
        id: rec.claimId,
        asset: parts[0],
        address: parts[1],
        amount: Number(parts[2]),
        status: rec.status || "",
        batchStatus: rec.batchStatus ?? null,
        createdAt: typeof rec.createdAt === "number" ? rec.createdAt : null,
      });
    }
    for (const item of store.history) {
      if (!item || typeof item.id !== "number") continue;
      const prev = byId.get(item.id);
      byId.set(item.id, {
        id: item.id,
        asset: item.asset || (prev ? prev.asset : "ckb"),
        address: item.address || (prev ? prev.address : ""),
        amount: Number.isFinite(item.amount) && item.amount > 0 ? item.amount : (prev ? prev.amount : 0),
        status: item.status || (prev ? prev.status : ""),
        batchStatus: item.batchStatus ?? (prev ? prev.batchStatus : null),
        createdAt: typeof item.createdAt === "number" ? item.createdAt : (prev ? prev.createdAt : null),
      });
    }
    for (const [id, payload] of recentDataCache.entries()) {
      const prev = byId.get(id);
      if (!prev) continue;
      byId.set(id, {
        id,
        asset: payload.asset || prev.asset,
        address: payload.address || prev.address,
        amount: Number.isFinite(Number(payload.amount)) && Number(payload.amount) > 0 ? Number(payload.amount) : prev.amount,
        status: payload.status || prev.status,
        batchStatus: payload.batch_status ?? prev.batchStatus,
        createdAt: typeof payload.created_at === "number" ? payload.created_at : prev.createdAt,
      });
    }
    const list = [...byId.values()];
    list.sort((a, b) => b.id - a.id);
    return list.slice(0, limit);
  }

  function collapseDetail() {
    const prevId = activeClaimId;
    const hadFocusInStatus = statusBox.contains(document.activeElement);
    stopElapsedTimer();
    if (pollTimer !== null) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
    pollGen += 1;
    activeClaimId = null;
    lastRendered = null;
    activeViewMode = "current";
    statusBox.hidden = true;
    statusBox.innerHTML = "";
    if (emptyState) emptyState.hidden = false;
    if (location.hash.startsWith("#claim=")) {
      history.replaceState(null, "", location.pathname + location.search);
    }
    renderRecentClaims();
    if (hadFocusInStatus && prevId !== null) {
      const btn = recentList ? recentList.querySelector(`[data-recent-id="${prevId}"]`) : null;
      if (btn) btn.focus();
    }
  }

  function openClaimFromRecent(id) {
    const cachedData = recentDataCache.get(id);
    const cachedMeta = recentStatusCache.get(id);
    const stored = recentItemsFromStorage().find((it) => it.id === id);
    const st = cachedData ? cachedData.status : (cachedMeta ? cachedMeta.status : (stored ? stored.status : ""));
    const bst = cachedData ? cachedData.batch_status : (cachedMeta ? cachedMeta.batch_status : (stored ? stored.batchStatus : null));
    const isTerm = bst === "rejected" || TERMINAL.has(st);
    const mode = (!isTerm || id === latestSessionClaimId) ? "current" : "detail";
    history.replaceState(null, "", `${location.pathname}${location.search}#claim=${id}`);
    if (cachedData && isTerm) {
      if (pollTimer !== null) {
        clearTimeout(pollTimer);
        pollTimer = null;
      }
      pollGen += 1;
      activeViewMode = mode;
      renderClaim(cachedData);
      return;
    }
    startPolling(id, mode);
  }

  function renderRecentClaims() {
    if (!recentSection || !recentList) return;
    const items = recentItemsFromStorage();
    if (railHint) {
      railHint.textContent = items.length > 0 ? `${t("rail.hint")} · ${items.length}` : t("rail.hint");
    }
    if (emptyDesc) {
      emptyDesc.textContent = t(items.length > 0 ? "rail.standbyDesc" : "rail.emptyDesc");
    }
    if (items.length < 1) {
      recentSection.hidden = true;
      recentList.innerHTML = "";
      return;
    }
    recentSection.hidden = false;
    recentList.innerHTML = items.map((item) => {
      const assetLabel = item.asset === "ckb" ? "CKB" : "cWBTC";
      const amt = `${Number(item.amount).toLocaleString("en-US")} ${assetLabel}`;
      const cached = recentStatusCache.get(item.id);
      const status = cached ? cached.status : item.status;
      const batchStatus = cached ? cached.batch_status : item.batchStatus;
      const createdAt = (cached && typeof cached.created_at === "number") ? cached.created_at : item.createdAt;
      const isTerm = batchStatus === "rejected" || TERMINAL.has(status);
      const stateKey = status
        ? (batchStatus === "rejected" ? "rejected" : status)
        : "";
      const stLabel = status
        ? (batchStatus === "rejected" ? shortStatusLabel("failed") : shortStatusLabel(status))
        : "";
      const timeStr = formatRecentTime(createdAt);
      const isActive = item.id === activeClaimId && !statusBox.hidden;
      const activeCls = isActive ? " is-active" : "";
      const ariaState = isActive && !isTerm
        ? ' aria-current="true"'
        : ` aria-expanded="${isActive ? "true" : "false"}"`;
      return (
        `<li><button type="button" class="recent-item${activeCls}" data-recent-id="${item.id}" aria-controls="status"${ariaState}>` +
        `<span class="recent-left"><span class="recent-id">#${item.id}</span>` +
        `<span class="recent-amount">${escapeHtml(amt)}</span></span>` +
        `<span class="recent-right">` +
        (timeStr ? `<span class="recent-time">${escapeHtml(timeStr)}</span>` : "") +
        (stLabel ? `<span class="recent-status" data-state="${escapeHtml(stateKey)}">${escapeHtml(stLabel)}</span>` : "") +
        CHEVRON_SVG +
        `</span></button></li>`
      );
    }).join("");

    recentList.querySelectorAll("[data-recent-id]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const id = Number(btn.dataset.recentId);
        if (!Number.isFinite(id)) return;
        if (id === activeClaimId && !statusBox.hidden) {
          const curData = lastRendered && lastRendered.data;
          const isTerm = curData && (curData.batch_status === "rejected" || TERMINAL.has(curData.status));
          if (isTerm) collapseDetail();
          return;
        }
        openClaimFromRecent(id);
      });
    });
  }

  function syncRecentClaimsStatus(excludeId) {
    if (typeof excludeId === "number") recentSyncAttempted.add(excludeId);
    const items = recentItemsFromStorage();
    for (const item of items) {
      if (recentSyncAttempted.has(item.id)) continue;
      const hasTerminal =
        (item.batchStatus === "rejected" || TERMINAL.has(item.status)) &&
        typeof item.createdAt === "number";
      if (hasTerminal) continue;
      recentSyncAttempted.add(item.id);
      fetch(`/api/claims/${item.id}`, { headers: { accept: "application/json" } })
        .then((res) => (res.ok ? res.json() : null))
        .then((data) => {
          if (!data || typeof data.id !== "number") return;
          updateStoredClaimMeta(item.id, data);
          renderRecentClaims();
        })
        .catch(() => {
          /* 后台静默同步失败不影响主流程 */
        });
    }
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
    if (data && typeof data.id === "number" && data.status) {
      updateStoredClaimMeta(data.id, data);
    }
    if (gen !== pollGen) {
      renderRecentClaims();
      return;
    }
    const unchanged =
      !statusBox.hidden &&
      activeClaimId === data.id &&
      lastRendered &&
      !lastRendered.extraNote &&
      lastRendered.data.status === data.status &&
      (lastRendered.data.batch_status ?? null) === (data.batch_status ?? null) &&
      (lastRendered.data.tx_hash ?? null) === (data.tx_hash ?? null) &&
      (lastRendered.data.rejection_reason ?? null) === (data.rejection_reason ?? null);
    if (!unchanged) {
      renderClaim(data);
    }
    if (data.batch_status === "rejected" || TERMINAL.has(data.status)) {
      refreshHistoryFirstPage();
      return; // 终态：停止轮询
    }
    schedulePoll(id, gen);
  }

  function renderClaimNote(id, note) {
    const fallback = recentItemsFromStorage(Infinity).find((item) => item.id === id)
      || { asset: "ckb", address: "", amount: 0 };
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

  function startPolling(id, mode = "current", deduped = false) {
    activeViewMode = mode;
    recentSyncAttempted.add(id);
    pollGen += 1; // 使旧申请的迟到响应失效
    const gen = pollGen;
    restoredSubmissionPoll = deduped ? gen : null;
    renderClaimNote(id, { key: "note.checking" });
    poll(id, gen);
  }

  /* ---------- submit ---------- */

  // 基本输入检查（服务端校验为准）：非空、测试网前缀、bech32/bech32m 校验及 cWBTC 锁脚本检查。
  function basicAddressCheck(address, asset) {
    if (!address) return "err.emptyAddress";
    if (address.length > 120) return "err.tooLongAddress";
    if (!/^ckt1[02-9ac-hj-np-z]+$/.test(address)) {
      return "err.invalidAddress";
    }
    const parsed = parseTestnetAddress(address);
    if (!parsed) return "err.invalidAddress";
    if (asset === "cwbtc" && !parsed.isStandardSighash) {
      return "err.cwbtcSecp256k1";
    }
    return null;
  }

  function formatRateLimitDetail(raw) {
    const cleaned = String(raw || "")
      .replace(/^quota exceeded:\s*/i, "")
      .replace(/\s*\(Beijing natural month\)\s*/i, "")
      .trim();
    if (!cleaned) return "";
    const zhMap = {
      "ckb monthly limit per address is 300,000 CKB": "每个地址每月最多领取 300,000 CKB。",
      "ckb rolling 24h limit per IP is 600,000 CKB": "每个 IP 24 小时内最多领取 600,000 CKB。",
      "cwbtc per-address cooldown is 10 minutes": "每个地址每 10 分钟限领 1 笔 cWBTC。",
      "cwbtc per-IP cooldown is 60 seconds": "每个 IP 每 60 秒限领 1 笔 cWBTC。",
      "cwbtc rolling 24h limit per address is 3 claims": "每个地址 24 小时内最多领取 3 笔 cWBTC。",
      "cwbtc rolling 24h limit per IP is 30 claims": "每个 IP 24 小时内最多领取 30 笔 cWBTC。",
      "cwbtc rolling 24h global limit is 200 claims": "全站 24 小时内最多领取 200 笔 cWBTC。",
    };
    if (currentLang === "zh" && zhMap[cleaned]) {
      return zhMap[cleaned];
    }
    let formatted = cleaned
      .replace(/^ckb\b/i, "CKB")
      .replace(/^cwbtc\b/i, "cWBTC");
    if (!/[.。!?]$/.test(formatted)) formatted += ".";
    return formatted;
  }

  async function submit(retry) {
    clearError();
    if (inflight) return;
    if (!isAssetAvailable(retry ? retry.asset : currentAsset)) {
      showError("cwbtc.unavailable");
      return;
    }
    const snapshot = retry || currentParams();
    if (!retry) {
      const problemKey = basicAddressCheck(snapshot.address, snapshot.asset);
      if (problemKey) {
        showError(problemKey);
        addressInput.focus();
        return;
      }
      snapshot.request_id = uuid();
      storePendingSubmissions([...pendingSubmissions, snapshot]);
    }

    const resolveSubmission = () => {
      storePendingSubmissions(pendingSubmissions.filter((p) => p.request_id !== snapshot.request_id));
    };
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
        body: JSON.stringify(snapshot),
      });
      if (!res.ok) {
        let detail = "";
        try {
          const body = await res.json();
          if (body && body.detail) detail = body.detail;
          else if (body && body.error) detail = body.error;
        } catch { /* ignore non-JSON body */ }
        if ([400, 409, 429].includes(res.status)) resolveSubmission();
        if (res.status === 429 && detail) {
          showError("err.rateLimit", { detail });
        } else if (res.status === 409 && detail) {
          showError("err.conflict", { detail });
        } else if (res.status === 400 && detail) {
          showError("err.badRequest", { detail });
        } else {
          showError("err.serverError");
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
      latestSessionClaimId = data.id;
      recentSyncAttempted.add(data.id);
      activeViewMode = "current";
      recordClaimId(snapshot, data.id);
      resolveSubmission();
      history.replaceState(null, "", `${location.pathname}${location.search}#claim=${data.id}`);
      startPolling(data.id, "current", data.deduped === true);
      refreshHistoryFirstPage();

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
  retrySubmissionBtn.addEventListener("click", () => {
    const pending = pendingSubmissions.at(-1);
    if (pending) submit(pending);
  });

  /* ---------- global claim history ---------- */

  const CKB_MINI_SVG =
    '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" aria-hidden="true">' +
    '<path d="M4 4l7.3 7.3H8.1V20H4V4Zm16 16-7.3-7.3h3.2V4H20v16Z" fill="currentColor"/>' +
    "</svg>";

  const CWBTC_MINI_SVG =
    '<svg viewBox="0 0 24 24" width="14" height="14" fill="none" aria-hidden="true">' +
    '<path d="M17.8 6.8a8.2 8.2 0 1 0 0 10.4" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>' +
    '<circle cx="18.6" cy="12" r="1.5" fill="currentColor"/>' +
    '<path d="M11 6.7V8m0 8v1.3M9.2 8h3.4c1.2 0 2 .7 2 1.8 0 .8-.5 1.4-1.3 1.7 1 .2 1.6.9 1.6 1.9 0 1.2-.9 2-2.3 2H9.2V8Zm0 3.7h3.3" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>' +
    "</svg>";

  function truncateMiddle(str, head, tail) {
    const s = String(str ?? "");
    if (s.length <= head + tail + 1) return s;
    return `${s.slice(0, head)}…${s.slice(-tail)}`;
  }

  function formatRelativeTime(epochSec) {
    if (typeof epochSec !== "number" || !Number.isFinite(epochSec)) return "";
    const diff = Math.max(0, Math.floor(Date.now() / 1000 - epochSec));
    if (diff < 10) return t("history.timeJustNow");
    if (diff < 60) return t("history.timeSecAgo", { n: diff });
    if (diff < 3600) return t("history.timeMinAgo", { n: Math.floor(diff / 60) });
    if (diff < 86400) return t("history.timeHourAgo", { n: Math.floor(diff / 3600) });
    return formatRecentTime(epochSec);
  }

  function formatFullDateTime(epochSec) {
    if (typeof epochSec !== "number" || !Number.isFinite(epochSec)) return "";
    const d = new Date(epochSec * 1000);
    if (Number.isNaN(d.getTime())) return "";
    const pad = (n) => String(n).padStart(2, "0");
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
  }

  function buildHistoryUrl(before) {
    const params = new URLSearchParams();
    params.set("limit", String(HISTORY_PAGE_SIZE));
    if (typeof before === "number" && Number.isFinite(before)) {
      params.set("before", String(before));
    }
    if (historyAsset === "ckb" || historyAsset === "cwbtc") {
      params.set("asset", historyAsset);
    }
    return `/api/claims/history?${params.toString()}`;
  }

  function mergeHistoryById(existing, incoming) {
    const map = new Map();
    for (const item of existing) {
      if (item && typeof item.id === "number") map.set(item.id, item);
    }
    for (const item of incoming) {
      if (item && typeof item.id === "number") map.set(item.id, item);
    }
    const merged = [...map.values()];
    merged.sort((a, b) => b.id - a.id);
    return merged;
  }

  function renderHistoryRow(item) {
    const isCkb = item.asset === "ckb";
    const assetLabel = isCkb ? "CKB" : "cWBTC";
    const iconCls = isCkb ? "is-ckb" : "is-cwbtc";
    const iconSvg = isCkb ? CKB_MINI_SVG : CWBTC_MINI_SVG;
    const amountStr = `${Number(item.amount).toLocaleString("en-US")} ${assetLabel}`;

    const fullAddr = String(item.address || "");
    const shortAddr = truncateMiddle(fullAddr, 10, 8);

    const rejected = item.batch_status === "rejected";
    const stateKey = rejected ? "rejected" : (item.status || "queued");
    const statusText = rejected ? shortStatusLabel("failed") : shortStatusLabel(item.status || "queued");

    const relTime = formatRelativeTime(item.created_at);
    const fullTime = formatFullDateTime(item.created_at);

    let txHtml = '<span class="history-tx-empty">—</span>';
    if (item.tx_hash) {
      const shortHash = truncateMiddle(item.tx_hash, 8, 6);
      const canLink = Boolean(service.explorer) && !rejected && item.status !== "failed";
      txHtml =
        `<button type="button" class="inline-copy-btn history-copy-btn history-tx-btn" data-copy-value="${escapeHtml(item.tx_hash)}" data-tooltip="${escapeHtml(t("claim.copyTooltip"))}" data-tooltip-default="${escapeHtml(t("claim.copyTooltip"))}" aria-label="${escapeHtml(t("claim.copyTooltip"))}: ${escapeHtml(item.tx_hash)}">` +
        `<span class="inline-copy-text">${escapeHtml(shortHash)}</span>` +
        `<span class="inline-copy-icon" aria-hidden="true">${COPY_ICON_SVG}</span>` +
        `</button>`;
      if (canLink) {
        const href = `${service.explorer}/transaction/${encodeURIComponent(item.tx_hash)}`;
        txHtml += `<a class="explorer-icon-link" href="${escapeHtml(href)}" target="_blank" rel="noopener" data-tooltip="${escapeHtml(t("claim.viewExplorer"))}" aria-label="${escapeHtml(t("claim.viewExplorer"))}">${EXTERNAL_LINK_ICON_SVG}</a>`;
      }
    }

    return (
      `<li class="history-row" data-history-id="${item.id}">` +
      `<div class="history-cell history-cell-amount"><span class="history-amount">` +
      `<span class="history-asset-icon ${iconCls}">${iconSvg}</span>` +
      `<span>${escapeHtml(amountStr)}</span>` +
      `</span></div>` +
      `<div class="history-cell history-cell-address">` +
      `<button type="button" class="inline-copy-btn history-copy-btn history-address-btn" data-copy-value="${escapeHtml(fullAddr)}" data-copy-address="${escapeHtml(fullAddr)}" data-tooltip="${escapeHtml(t("claim.copyAddrTooltip"))}" data-tooltip-default="${escapeHtml(t("claim.copyAddrTooltip"))}" aria-label="${escapeHtml(t("claim.copyAddrTooltip"))}: ${escapeHtml(fullAddr)}">` +
      `<span class="inline-copy-text">${escapeHtml(shortAddr)}</span>` +
      `<span class="inline-copy-icon" aria-hidden="true">${COPY_ICON_SVG}</span>` +
      `</button>` +
      `</div>` +
      `<div class="history-cell history-cell-status">` +
      `<span class="history-status" data-state="${escapeHtml(stateKey)}">${escapeHtml(statusText)}</span>` +
      `</div>` +
      `<div class="history-cell history-cell-time">` +
      `<time class="history-time" title="${escapeHtml(fullTime)}">${escapeHtml(relTime)}</time>` +
      `</div>` +
      `<div class="history-cell history-cell-tx"><span class="history-tx">${txHtml}</span></div>` +
      `</li>`
    );
  }

  function renderHistory() {
    if (!historyList || !historyTableWrap || !historyEmpty || !historyErrorBox) return;

    for (const btn of historyFilterBtns) {
      const active = (btn.dataset.historyAsset || "") === historyAsset;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-pressed", String(active));
    }

    const showInitialError = historyErrorState === "initial" && historyItems.length === 0;
    historyErrorBox.hidden = !showInitialError;
    if (showInitialError && historyErrorText) {
      historyErrorText.textContent = t("history.error");
    }

    if (historyItems.length > 0) {
      historyTableWrap.hidden = false;
      historyEmpty.hidden = true;
      historyList.innerHTML = historyItems.map(renderHistoryRow).join("");
    } else {
      historyTableWrap.hidden = true;
      historyList.innerHTML = "";
      historyEmpty.hidden = showInitialError || !historyLoaded;
    }

    const hasMore = historyNextBefore !== null;
    const showMoreError = historyErrorState === "more";
    if (historyMoreBtn) {
      historyMoreBtn.hidden = !hasMore;
      historyMoreBtn.disabled = historyLoading;
      historyMoreBtn.textContent = historyLoading && hasMore ? t("history.loading") : t("history.more");
    }
    if (historyMoreError) {
      historyMoreError.hidden = !showMoreError;
      historyMoreError.textContent = showMoreError ? t("history.moreError") : "";
    }
    if (historyFooter) {
      historyFooter.hidden = !hasMore && !showMoreError;
    }
  }

  async function loadHistoryInitial() {
    const gen = ++historyGen;
    historyLoading = true;
    historyErrorState = null;
    renderHistory();
    try {
      const res = await fetch(buildHistoryUrl(null), { headers: { accept: "application/json" } });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const data = await res.json();
      if (gen !== historyGen) return;
      historyItems = Array.isArray(data.items) ? data.items : [];
      historyNextBefore = typeof data.next_before === "number" ? data.next_before : null;
      historyLoaded = true;
      historyErrorState = null;
    } catch {
      if (gen !== historyGen) return;
      historyLoaded = true;
      historyErrorState = "initial";
    } finally {
      if (gen === historyGen) {
        historyLoading = false;
        renderHistory();
      }
    }
  }

  async function loadHistoryMore() {
    if (historyLoading || historyNextBefore === null) return;
    const gen = historyGen;
    const cursor = historyNextBefore;
    historyLoading = true;
    historyErrorState = null;
    renderHistory();
    try {
      const res = await fetch(buildHistoryUrl(cursor), { headers: { accept: "application/json" } });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const data = await res.json();
      if (gen !== historyGen) return;
      const incoming = Array.isArray(data.items) ? data.items : [];
      historyItems = mergeHistoryById(historyItems, incoming);
      historyNextBefore = typeof data.next_before === "number" ? data.next_before : null;
      historyErrorState = null;
    } catch {
      if (gen !== historyGen) return;
      historyErrorState = "more";
    } finally {
      if (gen === historyGen) {
        historyLoading = false;
        renderHistory();
      }
    }
  }

  async function refreshHistoryFirstPage() {
    if (historyLoading) return;
    const gen = historyGen;
    try {
      const res = await fetch(buildHistoryUrl(null), { headers: { accept: "application/json" } });
      if (!res.ok) return;
      const data = await res.json();
      if (gen !== historyGen) return;
      const incoming = Array.isArray(data.items) ? data.items : [];
      const hadOnlyFirstPage = historyItems.length <= HISTORY_PAGE_SIZE;
      historyItems = mergeHistoryById(historyItems, incoming);
      if (hadOnlyFirstPage) {
        historyNextBefore = typeof data.next_before === "number" ? data.next_before : null;
      }
      historyLoaded = true;
      if (historyErrorState === "initial") historyErrorState = null;
      renderHistory();
    } catch {
      /* 后台静默刷新失败不覆盖已有列表 */
    }
  }

  historyFilterBtns.forEach((btn) => {
    btn.addEventListener("click", () => {
      const nextAsset = btn.dataset.historyAsset || "";
      if (nextAsset === historyAsset && historyLoaded && historyErrorState !== "initial") return;
      historyAsset = nextAsset;
      historyItems = [];
      historyNextBefore = null;
      historyLoaded = false;
      loadHistoryInitial();
    });
  });

  if (historyRetryBtn) {
    historyRetryBtn.addEventListener("click", () => loadHistoryInitial());
  }

  if (historyMoreBtn) {
    historyMoreBtn.addEventListener("click", () => loadHistoryMore());
  }

  async function handleInlineCopy(btn) {
    const val = btn.dataset.copyValue;
    if (!val) return;
    const iconEl = btn.querySelector(".inline-copy-icon");
    const defaultTooltip = btn.dataset.tooltipDefault || t("claim.copyTooltip");
    if (btn._copyTimer) clearTimeout(btn._copyTimer);
    try {
      await navigator.clipboard.writeText(val);
      if (iconEl) iconEl.innerHTML = CHECK_ICON_SVG;
      btn.dataset.tooltip = t("claim.copiedTooltip");
      btn.classList.add("is-copied");
    } catch {
      btn.dataset.tooltip = t("claim.copyFailed");
    }
    btn._copyTimer = setTimeout(() => {
      if (document.contains(btn)) {
        if (iconEl) iconEl.innerHTML = COPY_ICON_SVG;
        btn.dataset.tooltip = defaultTooltip;
        btn.classList.remove("is-copied");
      }
      btn._copyTimer = null;
    }, 1600);
  }

  if (historyList) {
    historyList.addEventListener("click", (e) => {
      const btn = e.target.closest("[data-copy-value]");
      if (!btn) return;
      handleInlineCopy(btn);
    });
  }

  setInterval(() => {
    if (document.visibilityState === "visible" && historyLoaded) {
      refreshHistoryFirstPage();
    }
  }, HISTORY_REFRESH_MS);

  /* ---------- init: language + deep link + restore ---------- */

  if (currentLang !== "zh") {
    applyLanguage(currentLang, false);
  }

  const queryAsset = new URLSearchParams(location.search).get("asset");
  const deepLinked = queryAsset === "cwbtc" || queryAsset === "ckb";
  if (deepLinked) {
    setAsset(queryAsset, false);
  } else {
    updateAddressPlaceholder();
    setBusy(false);
  }

  // 刷新后恢复：以“最近实际受理的申请 ID”为准（本机记录中最大的
  // claimId）；无记录（含存储不可用）或访问外部 #claim= 链接时按其 ID 恢复。
  // 访问 / 或 /?asset=...（无 #claim=）或已完结超过 10 分钟时归档到顶部列表，
  // 并始终帮用户预填上次收款地址。
  renderRecentClaims();

  const hashMatch = location.hash.match(/^#claim=(\d+)$/);
  const hashId = hashMatch ? Number(hashMatch[1]) : null;
  const hasClaimHash = hashId !== null;
  const storedList = recentItemsFromStorage();
  const latestStored = storedList[0] || null;
  const isExternalHash = hasClaimHash && !hasStoredClaimId(hashId);
  const restoreId = isExternalHash ? hashId : (latestStored ? latestStored.id : hashId);

  syncRecentClaimsStatus(restoreId);

  if (restoreId !== null) {
    const fastArchived =
      !isExternalHash &&
      latestStored &&
      latestStored.id === restoreId &&
      shouldArchiveOnInit(latestStored.status, latestStored.batchStatus, latestStored.createdAt, hasClaimHash);

    if (fastArchived) {
      if (!addressInput.value.trim() && latestStored.address) {
        addressInput.value = latestStored.address;
        updateAddressFeedback();
      }
      if (hasClaimHash) {
        history.replaceState(null, "", location.pathname + location.search);
      }
      renderRecentClaims();
    } else {
      recentSyncAttempted.add(restoreId);
      const showImmediateNote =
        isExternalHash ||
        !latestStored ||
        (hasClaimHash &&
          typeof latestStored.createdAt === "number" &&
          !shouldArchiveOnInit(latestStored.status, latestStored.batchStatus, latestStored.createdAt, hasClaimHash));
      if (showImmediateNote) {
        renderClaimNote(restoreId, { key: "note.restored" });
      }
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
          if (data && typeof data.id === "number" && data.status) {
            updateStoredClaimMeta(data.id, data);
          }
          if (gen !== pollGen || !data) {
            renderRecentClaims();
            return;
          }
          const archived =
            !isExternalHash &&
            shouldArchiveOnInit(data.status, data.batch_status, data.created_at, hasClaimHash);
          if (archived) {
            activeClaimId = null;
            lastRendered = null;
            stopElapsedTimer();
            statusBox.hidden = true;
            statusBox.innerHTML = "";
            if (emptyState) emptyState.hidden = false;
            if (location.hash.startsWith("#claim=")) {
              history.replaceState(null, "", location.pathname + location.search);
            }
            if (!addressInput.value.trim() && data.address) {
              addressInput.value = data.address;
              updateAddressFeedback();
            }
            renderRecentClaims();
            return;
          }
          const isTerm = data.batch_status === "rejected" || TERMINAL.has(data.status);
          activeViewMode = isExternalHash && isTerm ? "detail" : "current";
          // 始终预填收款地址（空输入时）；显式 ?asset= 深链保留用户选定的资产 Tab。
          if (!addressInput.value.trim() && data.address) {
            addressInput.value = data.address;
            updateAddressFeedback();
          }
          if (!deepLinked && !isExternalHash) {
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
          if (!isTerm) {
            schedulePoll(restoreId, gen);
          }
          return;
        }
        // 非 2xx（404 / 暂时失败）：交给 poll 的既有分支处理
        poll(restoreId, gen);
      })();
    }
  }

  window.addEventListener("hashchange", () => {
    const m = location.hash.match(/^#claim=(\d+)$/);
    if (!m) return;
    const id = Number(m[1]);
    if (!Number.isFinite(id) || (id === activeClaimId && !statusBox.hidden)) return;
    const cachedData = recentDataCache.get(id);
    const cachedMeta = recentStatusCache.get(id);
    const st = cachedData ? cachedData.status : (cachedMeta ? cachedMeta.status : "");
    const bst = cachedData ? cachedData.batch_status : (cachedMeta ? cachedMeta.batch_status : null);
    const isTerm = bst === "rejected" || TERMINAL.has(st);
    const mode = (!isTerm || id === latestSessionClaimId) ? "current" : "detail";
    if (cachedData && isTerm) {
      if (pollTimer !== null) {
        clearTimeout(pollTimer);
        pollTimer = null;
      }
      pollGen += 1;
      activeViewMode = mode;
      renderClaim(cachedData);
      return;
    }
    startPolling(id, mode);
  });

  if (window.matchMedia("(pointer: fine)").matches &&
      (document.activeElement === document.body || !document.activeElement)) {
    addressInput.focus();
  }
})();
