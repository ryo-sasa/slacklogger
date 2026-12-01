"use strict";

// Supplementary, synthetic-only browser checks. No database, Slack, WSL, or
// dependency download. Requires an already-installed Playwright Node module
// (or Python Playwright's driver/package via PLAYWRIGHT_MODULE_PATH) and Chrome.
// Run: node --test apps/slacklogger/dev-ui/tests/browser_ui_test.cjs
// Optional: UI_TEST_BROWSER_EXECUTABLE, UI_TEST_BROWSER_CHANNEL,
// UI_TEST_ARTIFACT_DIR (screenshots contain only the synthetic fixtures below).
const assert = require("node:assert/strict");
const { createHash } = require("node:crypto");
const fs = require("node:fs/promises");
const http = require("node:http");
const path = require("node:path");
const { before, after, test } = require("node:test");

function installedPlaywright() {
  for (const name of [process.env.PLAYWRIGHT_MODULE_PATH, "playwright", "playwright-core"].filter(Boolean)) {
    try {
      return require(name);
    } catch {
      // Try only existing modules; never install dependencies implicitly.
    }
  }
  throw new Error("An installed Playwright module is required; set PLAYWRIGHT_MODULE_PATH. No checks were skipped.");
}

const { chromium } = installedPlaywright();
const ASSET_ROOT = path.resolve(__dirname, "..");
const TOKEN = { a: "synthetic-ui-session-a", b: "synthetic-ui-session-b" };
const W = { a: "synthetic-workspace-a", a2: "synthetic-workspace-a2", b: "synthetic-workspace-b" };
const C = { a: "synthetic-channel-a", a2: "synthetic-channel-a2", other: "synthetic-channel-other", b: "synthetic-channel-b" };
const CSP = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; font-src 'self'; media-src 'none'; object-src 'none'; frame-src 'none'; worker-src 'none'; manifest-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";
const ERROR_MARKER = "UNTRUSTED_SYNTHETIC_ERROR";
const HOSTILE = '<img src="https://external.invalid/track" onerror="window.__inlineExecuted=true">';
const FILE = { id: "synthetic-file", name: "unsafe/\u202e.html", size: 42, mime_type: "text/html", state: "ready" };
const UNRESOLVED = ["metadata_missing", "tombstoned", "deleted", "access_limited", "hidden_by_limit"].map((reason, index) => ({
  id: `00000000-0000-4000-8000-${String(index).padStart(12, "0")}`,
  slack_file_id: `F_SYNTHETIC_${index}`, name: index === 0 ? null : index === 1 ? HOSTILE : "合成資料.txt",
  mime_type: null, size: null, reason,
}));

function message(id, workspace, channel, text, extra = {}) {
  return {
    id, workspace_id: workspace, channel_id: channel,
    source: { team_id: "T_SYNTHETIC", channel_id: "C_SYNTHETIC", ts: "1790816400.123456", thread_ts: null },
    author: { slack_user_id: "U_SYNTHETIC", display_name: "合成 利用者" },
    body: { text, format: "slack_mrkdwn" },
    thread: { parent_missing: false, stored_reply_count: 2 },
    files: [], state: "visible", content_version: "synthetic-ui-v1", ...extra,
  };
}

const M = {
  a: message("synthetic-message-a", W.a, C.a, "合成データ: 記録した会話を、このアーカイブで確認します。", { files: [FILE], unresolved_files: UNRESOLVED }),
  old: message("synthetic-message-old", W.a, C.a, "合成データ: 過去ページの保存済みメッセージ。", {
    source: { team_id: "T_SYNTHETIC", channel_id: "C_SYNTHETIC", ts: "1790730000.000001", thread_ts: null },
  }),
  a2: message("synthetic-message-a2", W.a, C.a2, "合成データ: 別チャンネルの記録。"),
  other: message("synthetic-message-other", W.a2, C.other, "合成データ: 別ワークスペースの記録。"),
  b: message("synthetic-message-b", W.b, C.b, "合成データ: 利用者Bだけに許可された記録。"),
  reply: message("synthetic-reply", W.a, C.a, "合成データ: 保存済みの返信です。", {
    source: { team_id: "T_SYNTHETIC", channel_id: "C_SYNTHETIC", ts: "1790816500.000001", thread_ts: "1790816400.123456" },
  }),
  reply2: message("synthetic-reply-page2", W.a, C.a, "合成データ: 次ページの返信です。"),
  hostile: message("synthetic-hostile", W.a, C.a, HOSTILE, {
    author: { slack_user_id: "U_SYNTHETIC", display_name: HOSTILE }, content_version: HOSTILE,
  }),
};

let browser;
let server;
let origin;
let mock;
const results = [];

function newMock() {
  return {
    requests: [], holds: new Map(), activeHolds: new Set(),
    status: { [W.a]: 3, [W.a2]: 1, [W.b]: 1 },
    nextStatusCode: null, threadCursorStale: false,
  };
}

function holdNext(kind) {
  let arrive;
  let release;
  const held = { arrived: new Promise((resolve) => { arrive = resolve; }), wait: new Promise((resolve) => { release = resolve; }) };
  held.release = release;
  held.arrive = arrive;
  mock.holds.set(kind, held);
  mock.activeHolds.add(held);
  return held;
}

async function pause(kind) {
  const held = mock.holds.get(kind);
  if (held) {
    mock.holds.delete(kind);
    held.arrive();
    await held.wait;
    mock.activeHolds.delete(held);
  }
}

async function arrived(held) {
  let timer;
  try {
    await Promise.race([
      held.arrived,
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error("Synthetic request barrier timed out")), 7000); }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

function send(response, status, value, contentType = "application/json; charset=utf-8") {
  if (response.destroyed) return;
  const bytes = Buffer.isBuffer(value) ? value : Buffer.from(JSON.stringify(value));
  response.writeHead(status, {
    "Content-Type": contentType, "Content-Length": bytes.length,
    "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": CSP, "Referrer-Policy": "no-referrer",
    "Cross-Origin-Resource-Policy": "same-origin",
  });
  response.end(bytes);
}

function error(response, status) {
  send(response, status, { error: { code: "synthetic_error", message: ERROR_MARKER, request_id: "synthetic" } });
}

async function handle(request, response) {
  const url = new URL(request.url, origin);
  const assets = { "/": ["index.html", "text/html"], "/app.js": ["app.js", "application/javascript"], "/style.css": ["style.css", "text/css"] };
  if (assets[url.pathname]) {
    const [name, mime] = assets[url.pathname];
    send(response, 200, await fs.readFile(path.join(ASSET_ROOT, name)), `${mime}; charset=utf-8`);
    return;
  }
  if (!url.pathname.startsWith("/api/v1/")) return error(response, 404);
  const authorization = request.headers.authorization;
  const profile = authorization === `Bearer ${TOKEN.a}` ? "a" : authorization === `Bearer ${TOKEN.b}` ? "b" : null;
  const parts = url.pathname.split("/");
  let body = null;
  if (request.method === "POST") {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
  }
  mock.requests.push({ method: request.method, path: url.pathname, query: url.search, profile, body, cookie: Boolean(request.headers.cookie) });
  if (!profile) return error(response, 401);
  if (url.pathname === "/api/v1/me") {
    await pause("me");
    return send(response, 200, {
      id: `synthetic-principal-${profile}`, display_name: "合成検証利用者",
      workspaces: profile === "a"
        ? [{ id: W.a, display_name: "合成ワークスペース A" }, { id: W.a2, display_name: "合成ワークスペース A2" }]
        : [{ id: W.b, display_name: "合成ワークスペース B" }],
    });
  }
  const workspace = parts[4];
  if (!(profile === "a" ? [W.a, W.a2] : [W.b]).includes(workspace)) return error(response, 404);
  const resource = parts[5];
  if (resource === "channels" && parts.length === 6) {
    const ids = workspace === W.a ? [C.a, C.a2] : workspace === W.a2 ? [C.other] : [C.b];
    const paged = workspace === W.a;
    const items = (paged ? [url.searchParams.has("cursor") ? ids[1] : ids[0]] : ids).map((id) => ({
      id, workspace_id: workspace, slack_channel_id: "C_SYNTHETIC", kind: "public",
      name: id === C.a ? "synthetic-archive" : id === C.a2 ? "synthetic-design" : "synthetic-notes",
    }));
    await pause("channels");
    return send(response, 200, { items, next_cursor: paged && !url.searchParams.has("cursor") ? "synthetic-channel-page2" : null });
  }
  if (resource === "channels" && parts[7] === "messages") {
    const channel = parts[6];
    const item = Object.values(M).find((entry) => entry.workspace_id === workspace && entry.channel_id === channel);
    if (!item) return error(response, 404);
    await pause("timeline");
    return send(response, 200, {
      items: [url.searchParams.has("cursor") && channel === C.a ? M.old : item],
      next_cursor: channel === C.a && !url.searchParams.has("cursor") ? "synthetic-timeline-page2" : null,
    });
  }
  if (resource === "messages" && parts[7] === "thread") {
    await pause("thread");
    if (url.searchParams.has("cursor") && mock.threadCursorStale) return error(response, 409);
    return send(response, 200, {
      parent: parts[6] === M.reply.id ? null : M.a, parent_missing: parts[6] === M.reply.id,
      replies: { items: [url.searchParams.has("cursor") ? M.reply2 : M.reply], next_cursor: url.searchParams.has("cursor") ? null : "synthetic-thread-page2" },
    });
  }
  if (resource === "search" && request.method === "POST") {
    await pause("search");
    if (body.mode === "semantic") return error(response, 503);
    if (body.query === "missing") return error(response, 404);
    if (body.cursor) return error(response, 409);
    return send(response, 200, {
      items: [{ message: body.query === "reply" ? M.reply : body.query === "hostile" ? M.hostile : M.a, score: null }],
      next_cursor: "synthetic-search-page2", executed_modes: ["literal"], partial: body.query === "partial",
    });
  }
  if (resource === "status") {
    const count = mock.status[workspace];
    const code = mock.nextStatusCode;
    mock.nextStatusCode = null;
    await pause("status");
    if (code) return error(response, code);
    return send(response, 200, { channel_count: workspace === W.a ? 2 : 1, message_count: count, pending_jobs: 1, semantic_ready: false, mode: "d0" });
  }
  if (resource === "files" && parts[7] === "content") {
    await pause("file");
    return send(response, 200, Buffer.alloc(42, "S"), "text/html");
  }
  return error(response, 404);
}

before(async () => {
  mock = newMock();
  server = http.createServer((request, response) => {
    handle(request, response).catch(() => error(response, 500));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  origin = `http://127.0.0.1:${server.address().port}`;
  browser = await chromium.launch({
    headless: true,
    ...(process.env.UI_TEST_BROWSER_EXECUTABLE
      ? { executablePath: process.env.UI_TEST_BROWSER_EXECUTABLE }
      : { channel: process.env.UI_TEST_BROWSER_CHANNEL || "chrome" }),
  });
});

after(async () => {
  for (const held of mock?.activeHolds || []) held.release();
  await browser?.close();
  if (server) {
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
  }
  if (process.env.UI_TEST_ARTIFACT_DIR) {
    await fs.mkdir(process.env.UI_TEST_ARTIFACT_DIR, { recursive: true });
    const sourceHashes = {};
    for (const name of ["index.html", "style.css", "app.js", "tests/browser_ui_test.cjs", "tests/static_contract_test.cjs", "tests/browser_mock_test.py"]) {
      sourceHashes[name] = createHash("sha256").update(await fs.readFile(path.join(ASSET_ROOT, name))).digest("hex");
    }
    await fs.writeFile(path.join(process.env.UI_TEST_ARTIFACT_DIR, "browser-checks.json"), JSON.stringify({
      scope: "Mac-or-local supplementary synthetic browser checks; not WSL API/DB verification",
      platform: process.platform, nodeVersion: process.version, browserVersion: browser?.version(),
      checks: results, sourceHashes, ownedBrowserAndServerClosed: !server?.listening,
    }, null, 2));
  }
});

async function check(condition, name) {
  assert.ok(condition, name);
}

function browserCheck(name, run) {
  test(name, { timeout: 45000, concurrency: false }, async () => {
    mock = newMock();
    const context = await browser.newContext({ viewport: { width: 1440, height: 1000 }, acceptDownloads: true, reducedMotion: "reduce" });
    const page = await context.newPage();
    page.setDefaultTimeout(7000);
    let externalRequests = 0;
    let pageErrors = 0;
    page.on("pageerror", () => { pageErrors += 1; });
    await context.route("**/*", (route) => {
      if (new URL(route.request().url()).origin !== origin) {
        externalRequests += 1;
        return route.abort();
      }
      return route.continue();
    });
    await page.addInitScript(() => {
      window.__inlineExecuted = false;
      window.__blobEvents = { created: 0, types: [], revoked: 0 };
      window.__requestOptions = [];
      const create = URL.createObjectURL.bind(URL);
      const revoke = URL.revokeObjectURL.bind(URL);
      URL.createObjectURL = (blob) => {
        window.__blobEvents.created += 1;
        window.__blobEvents.types.push(blob.type);
        return create(blob);
      };
      URL.revokeObjectURL = (url) => { window.__blobEvents.revoked += 1; return revoke(url); };
      const fetchOriginal = window.fetch.bind(window);
      window.fetch = (url, options) => {
        window.__requestOptions.push({ credentials: options.credentials, cache: options.cache, mode: options.mode, redirect: options.redirect, referrerPolicy: options.referrerPolicy });
        return fetchOriginal(url, options);
      };
    });
    let passed = false;
    try {
      await page.goto(origin);
      await run(page, context);
      await check(pageErrors === 0, "No JavaScript page errors");
      await check(externalRequests === 0, "No non-loopback or external requests");
      await check(mock.requests.every((request) => request.profile && !request.cookie), "API requests authenticate without cookies");
      passed = true;
    } catch (failure) {
      // Never emit authorization values, message/query text, or raw API errors.
      // Named assertions retain useful diagnostics without payload serialization.
      const location = String(failure.stack).match(/browser_ui_test\.cjs:\d+:\d+/)?.[0] || "unknown test action";
      throw new Error(failure instanceof assert.AssertionError ? failure.message : `${name}: browser action or fixture barrier failed at ${location}`);
    } finally {
      results.push({ name, passed, externalRequests, pageErrors });
      for (const held of mock.activeHolds) held.release();
      await context.close();
    }
  });
}

async function upload(page, profile, value = TOKEN[profile]) {
  await page.locator("#profileSelect").selectOption(profile);
  await page.locator("#tokenFile").setInputFiles({ name: "synthetic.token", mimeType: "text/plain", buffer: Buffer.from(value) });
}

async function waitMessage(page, id) {
  await page.waitForFunction((expected) => [...document.querySelectorAll("#messageList .message-card")].some((card) => card.dataset.messageId === expected), id);
}

async function ready(page, profile = "a") {
  await upload(page, profile);
  await waitMessage(page, profile === "a" ? M.a.id : M.b.id);
  await page.waitForFunction(() => document.querySelector("#statusMessages").textContent !== "—");
}

async function search(page, query, mode = "literal") {
  await page.locator("#searchFilters").evaluate((node) => { node.open = true; });
  await page.locator("#searchQuery").fill(query);
  await page.locator("#searchMode").selectOption(mode);
  await page.locator("#searchForm button[type=submit]").click();
  await page.waitForFunction(() => document.querySelector("#messageList").getAttribute("aria-busy") === "false");
}

async function shot(page, name, fullPage = false) {
  if (!process.env.UI_TEST_ARTIFACT_DIR) return;
  await fs.mkdir(process.env.UI_TEST_ARTIFACT_DIR, { recursive: true });
  await page.screenshot({ path: path.join(process.env.UI_TEST_ARTIFACT_DIR, `${name}.png`), fullPage });
}

browserCheck("authenticated desktop archive and truthful collection boundaries", async (page) => {
  await check(mock.requests.length === 0, "No API access before a token is selected");
  await ready(page);
  await check(await page.locator("#tokenFile").inputValue() === "", "File input is cleared after reading");
  await check(await page.locator("#principalName").textContent() === "合成検証利用者", "Authenticated identity is supplied by the API, not a mock user list");
  await check(await page.locator("#statusMessages").textContent() === "3", "Archive counts come from the API");
  await check(await page.locator("#navigationPane").evaluate((node) => getComputedStyle(node).backgroundColor) === "rgb(59, 38, 63)", "Plum rail token is applied");
  await check(await page.locator(".app-grid").evaluate((node) => getComputedStyle(node).gridTemplateColumns.trim().split(/\s+/).length) === 3, "Desktop uses three columns");
  await check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Desktop has no horizontal overflow");
  await check(await page.locator(".archive-proposal").textContent().then((text) => text.includes("取得設定案") && text.includes("実行中の設定ではありません") && text.includes("監視API未提供")), "Collector proposal is not a live status");
  await check(await page.locator("[contenteditable], textarea").count() === 0, "Read-only archive has no composer");
  await check(await page.locator(".day-divider").count() === 1, "Timeline days derive from source timestamps");
  await check(await page.locator("#messageList time").first().getAttribute("datetime") === new Date(1790816400123).toISOString(), "Displayed dates derive from source seconds without changing raw precision");
  await page.locator("#messageList .message-record summary").first().click();
  await check(await page.locator("#messageList .provenance-band").textContent().then((text) => text.includes(M.a.source.ts) && text.includes(M.a.content_version)), "Exact original time and version remain inspectable");
  await page.locator("#messageList .message-actions button").first().click();
  await page.waitForFunction(() => document.querySelector("#threadCount").textContent === "1");
  await check(await page.locator("#threadView .message-card").count() === 2, "Thread shows API parent and reply");
  await check(await page.locator("#threadContext").textContent().then((text) => text.includes("#synthetic-archive")), "Thread identifies its API-backed channel");
  await shot(page, "desktop-1440");
});

browserCheck("unresolved attachments stay inert across feed, search, thread and session cleanup", async (page) => {
  await ready(page);
  const rows = page.locator("#messageList .unresolved-attachment-row");
  await check(await rows.count() === 5, "Feed includes each unresolved attachment alongside the body");
  await check(await page.locator("#messageList .message-text").textContent() === M.a.body.text, "Unresolved metadata does not replace the body");
  await check(await rows.locator("button, a, img").count() === 0, "Unresolved cards expose no download or active metadata");
  await check(await rows.first().textContent().then((text) => text.includes("名称不明") && text.includes("添付情報未解決")), "Null name gets a UI-only fallback and explicit unresolved label");
  await check(await rows.nth(1).textContent().then((text) => text.includes(HOSTILE)), "Hostile known name remains literal text");
  await check(await rows.nth(2).textContent().then((text) => text.includes("合成資料.txt")), "Known names remain available");
  await check((await rows.locator(".unresolved-attachment-reason").allTextContents()).join("|") === "メタデータ不足|削除済み記録|削除済み|アクセス制限|表示上限制限", "Reasons use only fixed labels");
  await check(await page.locator("#messageList .attachment-row button").count() === 1, "Only the complete ready attachment has a download action");
  await page.locator("#messageList .message-actions button").click();
  await page.waitForFunction(() => document.querySelector("#threadCount").textContent === "1");
  await check(await page.locator("#threadView .unresolved-attachment-row").count() === 5, "Thread parent uses the same inert cards");
  await search(page, "mixed");
  await check(await rows.count() === 5, "Search re-render preserves unresolved cards");
  await search(page, "reply");
  await check(await rows.count() === 0, "Old messages without the extension remove obsolete unresolved cards");
  await check(!mock.requests.some((request) => request.path.includes("/files/")), "Rendering unresolved metadata never fetches file content");
  await check(await page.evaluate(() => !window.__inlineExecuted && window.__blobEvents.created === 0), "Metadata executes nothing and creates no download blobs");
  await upload(page, "b");
  await waitMessage(page, M.b.id);
  await check(await page.locator(".unresolved-attachment-row").count() === 0, "Session changes clear all previous unresolved metadata");
  await ready(page);
  await check(await rows.count() === 5, "Re-authenticated feed can show its own unresolved metadata");
  mock.nextStatusCode = 401;
  await page.locator("#refreshStatus").click();
  await page.waitForFunction(() => document.querySelector("#authStatus").getAttribute("data-state") === "error");
  await check(await page.locator(".unresolved-attachment-row").count() === 0, "Current access loss clears unresolved cards in every view");
});

browserCheck("pagination, period filters, search recovery and return to channel", async (page) => {
  await ready(page);
  await page.locator("#moreChannels").click();
  await page.waitForFunction(() => document.querySelectorAll("#channelList button").length === 2);
  await page.locator("#moreResults").click();
  await waitMessage(page, M.old.id);
  await check(await page.locator(".day-divider").count() === 2, "Older timeline page gets its own day divider");
  await page.locator("#searchFilters summary").click();
  await page.locator("#fromTime").fill("2026-10-01T10:00");
  await page.locator("#toTime").fill("2026-10-01T09:00");
  const beforeInvalidPeriod = mock.requests.filter((entry) => entry.method === "POST").length;
  await search(page, "reply");
  await check(mock.requests.filter((entry) => entry.method === "POST").length === beforeInvalidPeriod, "Reversed period is rejected before network access");
  await page.locator("#fromTime").fill("2026-10-01T09:00");
  await page.locator("#toTime").fill("2026-10-01T10:00");
  await search(page, "reply");
  await waitMessage(page, M.reply.id);
  const request = mock.requests.filter((entry) => entry.method === "POST").at(-1);
  const expected = await page.evaluate(() => [new Date(document.querySelector("#fromTime").value).toISOString(), new Date(document.querySelector("#toTime").value).toISOString()]);
  await check(request.body.from === expected[0] && request.body.to === expected[1], "Local date inputs are sent as UTC ISO times");
  await check(request.body.channel_ids.length === 1 && request.body.channel_ids[0] === C.a && request.query === "", "Search scope is bound and query is never in URL");
  await page.locator("#channelOnly").uncheck();
  await search(page, "literal %_ 日本語");
  const literalRequest = mock.requests.filter((entry) => entry.method === "POST").at(-1);
  await check(literalRequest.body.query === "literal %_ 日本語" && literalRequest.body.channel_ids.length === 0 && literalRequest.query === "", "Literal symbols and workspace-wide scope are sent without rewriting or URL exposure");
  await search(page, "reply");
  await waitMessage(page, M.reply.id);
  await check(await page.locator("#messageList .message-channel").textContent().then((text) => text.includes("synthetic-archive")), "Search hits retain channel context");
  await page.locator("#moreResults").click();
  await page.waitForFunction(() => document.querySelector("#resultsMeta").dataset.state === "error");
  await check(await page.locator("#moreResults").isHidden(), "Stale search cursor is removed");
  await page.locator("#refreshResults").click();
  await waitMessage(page, M.reply.id);
  await search(page, "partial");
  await check(await page.locator("#resultsMeta").textContent().then((text) => text.includes("一部の結果")), "Partial search is explicitly labeled");
  await search(page, "synthetic", "semantic");
  await check(await page.locator("#resultsMeta").textContent().then((text) => text.includes("意味検索は現在利用できません")), "Semantic unavailability has an honest safe error");
  await check(await page.locator("#messageList").textContent().then((text) => !text.includes("検索しています")), "Failed search does not leave a fake loading state");
  await page.locator("#backToTimeline").click();
  await waitMessage(page, M.a.id);
  await check(await page.locator("#backToTimeline").isHidden(), "Return action restores the actual channel timeline");
});

browserCheck("token validation, profile boundaries, logout and pagehide", async (page) => {
  await ready(page);
  await ready(page, "b");
  await page.locator("#profileSelect").selectOption("a");
  await waitMessage(page, M.a.id);
  let count = mock.requests.filter((entry) => entry.path === "/api/v1/me").length;
  await upload(page, "a", `${TOKEN.a}\n`);
  await page.waitForFunction(() => document.querySelector("#authStatus").dataset.state === "error");
  await check(await page.locator("#authStatus").getAttribute("data-state") === "error", "Whitespace token is rejected");
  await check(await page.locator("#messageList .message-card").count() === 0, "Invalid replacement token clears old content");
  await upload(page, "a", "x".repeat(4097));
  await check(mock.requests.filter((entry) => entry.path === "/api/v1/me").length === count, "Oversized and whitespace tokens never hit API");
  await ready(page);
  await page.locator("#searchQuery").fill("synthetic query");
  await page.locator("#clearToken").click();
  await page.locator("#profileSelect").selectOption("b");
  await check(await page.locator("#clearToken").isDisabled() && await page.locator("#searchQuery").inputValue() === "", "Logout clears both profiles and search input");
  await check(await page.evaluate((tokens) => !document.body.textContent.includes(tokens.a) && !document.body.textContent.includes(tokens.b) && !location.href.includes(tokens.a) && !location.href.includes(tokens.b), TOKEN), "No token is rendered or put in URL");
  await check(await page.evaluate(() => Object.keys(localStorage).length === 0 && Object.keys(sessionStorage).length === 0), "No browser token storage");
  await ready(page);
  await page.evaluate(() => window.dispatchEvent(new Event("pagehide")));
  await check(await page.evaluate(() => state.tokens.a === null && state.tokens.b === null && state.controllers.size === 0), "Pagehide clears memory and requests");
  await check(await page.locator("#messageList .message-card").count() === 0, "Pagehide clears archive content");
});

browserCheck("delayed token file and principal responses cannot cross profiles", async (page) => {
  await page.evaluate(() => {
    window.__heldTokenText = null;
    loadTokenFile({ size: 30, text: () => new Promise((resolve) => { window.__heldTokenText = resolve; }) });
  });
  await ready(page, "b");
  await page.evaluate((value) => window.__heldTokenText(value), TOKEN.a);
  await check(await page.evaluate(() => state.tokens.a === null && state.profile === "b"), "Late token file read is discarded");
  const held = holdNext("me");
  await upload(page, "a");
  await arrived(held);
  await page.locator("#profileSelect").selectOption("b");
  await waitMessage(page, M.b.id);
  held.release();
  await page.waitForTimeout(100);
  await check(await page.locator("#workspaceList button").count() === 1 && await page.locator("#messageList .message-card").getAttribute("data-message-id") === M.b.id, "Late principal response cannot restore A content");
});

browserCheck("delayed timeline and channel requests stay in their session and workspace", async (page) => {
  await ready(page);
  const timeline = holdNext("timeline");
  await page.locator("#refreshResults").click();
  await arrived(timeline);
  await ready(page, "b");
  timeline.release();
  await page.waitForTimeout(100);
  await check(await page.locator("#messageList .message-card").getAttribute("data-message-id") === M.b.id, "Session switch discards delayed timeline");
  const channels = holdNext("channels");
  await upload(page, "a");
  await arrived(channels);
  await page.locator("#workspaceList button").nth(1).click();
  await waitMessage(page, M.other.id);
  channels.release();
  await page.waitForTimeout(100);
  await check(await page.locator("#messageList .message-card").getAttribute("data-message-id") === M.other.id && await page.locator("#channelCount").textContent() === "1", "Delayed channels cannot overwrite a new workspace");
});

browserCheck("status guards reject workspace ABA, old 401 and out-of-order refresh", async (page) => {
  await ready(page);
  mock.status[W.a] = 777;
  mock.nextStatusCode = 401;
  const oldStatus = holdNext("status");
  await page.locator("#refreshStatus").click();
  await arrived(oldStatus);
  await page.locator("#workspaceList button").nth(1).click();
  await waitMessage(page, M.other.id);
  mock.status[W.a] = 3;
  await page.locator("#workspaceList button").first().click();
  await waitMessage(page, M.a.id);
  await page.waitForFunction(() => document.querySelector("#statusMessages").textContent === "3");
  oldStatus.release();
  await page.waitForTimeout(100);
  await check(await page.locator("#statusMessages").textContent() === "3" && await page.locator("#authStatus").getAttribute("data-state") === "ready", "Old workspace 401 cannot expire the reselected session");
  mock.status[W.a] = 888;
  const refresh = holdNext("status");
  await page.locator("#refreshStatus").click();
  await arrived(refresh);
  mock.status[W.a] = 4;
  await page.locator("#refreshStatus").click();
  await page.waitForFunction(() => document.querySelector("#statusMessages").textContent === "4");
  refresh.release();
  await page.waitForTimeout(100);
  await check(await page.locator("#statusMessages").textContent() === "4", "Earlier status refresh cannot overwrite latest result");
  mock.nextStatusCode = 503;
  await page.locator("#refreshStatus").click();
  await page.waitForFunction(() => document.querySelector("#statusMessage").dataset.state === "error");
  await check(await page.locator("#statusMessages").textContent() === "—", "Failed status request removes misleading previous counts");
});

browserCheck("thread close cancels display, missing parents and stale reply cursors", async (page) => {
  await ready(page);
  const held = holdNext("thread");
  await page.locator("#messageList .message-actions button").first().click();
  await arrived(held);
  await page.locator("#closeThread").click();
  held.release();
  await page.waitForTimeout(100);
  await check(await page.locator("#threadCount").textContent() === "—" && await page.locator("#threadView .message-card").count() === 0, "Closed thread cannot receive a late response");
  await check(await page.evaluate(() => document.activeElement.closest("#messageList") !== null), "Desktop thread close returns keyboard focus");
  await search(page, "reply");
  await page.locator("#messageList .message-actions button").first().click();
  await page.waitForFunction(() => document.querySelector("#threadCount").textContent === "1");
  await check(await page.locator(".parent-missing-note").count() === 1, "Missing parent is explicit rather than invented");
  mock.threadCursorStale = true;
  await page.locator("#moreReplies").click();
  await page.waitForFunction(() => document.querySelector("#threadView [data-state=error]") !== null);
  await check(await page.locator("#moreReplies").isHidden(), "Stale reply cursor is removed");
  mock.threadCursorStale = false;
  await page.locator("#messageList .message-actions button").first().click();
  await page.waitForFunction(() => document.querySelector("#threadCount").textContent === "1");
  await page.locator("#moreReplies").click();
  await page.waitForFunction(() => document.querySelector("#threadCount").textContent === "2");
  await check(await page.locator("#threadView .message-card").count() === 2, "Reply pagination uses the API cursor");
});

browserCheck("attachments stay authenticated, inert and revoked across view changes", async (page) => {
  await ready(page);
  await page.locator("#moreChannels").click();
  await page.waitForFunction(() => document.querySelectorAll("#channelList button").length === 2);
  const held = holdNext("file");
  await page.locator("#messageList .attachment-row button").click();
  await arrived(held);
  await page.locator("#channelList button").nth(1).click();
  await waitMessage(page, M.a2.id);
  held.release();
  await page.waitForTimeout(100);
  await check(await page.evaluate(() => window.__blobEvents.created === 0), "Detached attachment does not get a late Blob URL");
  await page.locator("#channelList button").first().click();
  await waitMessage(page, M.a.id);
  await page.locator("#messageList .attachment-row button").click();
  const link = page.locator("#messageList a[download]");
  await link.waitFor();
  await check(await link.getAttribute("download") === "unsafe_.html", "Download filename strips path and bidi controls");
  await check(await page.evaluate(() => window.__blobEvents.types.every((type) => type === "application/octet-stream")), "Active attachment MIME is never rendered inline");
  const downloadEvent = page.waitForEvent("download");
  await link.click();
  const download = await downloadEvent;
  await check(download.suggestedFilename() === "unsafe_.html", "Browser forces the authenticated attachment to download");
  await download.cancel();
  await page.locator("#channelList button").nth(1).click();
  await waitMessage(page, M.a2.id);
  await check(await page.evaluate(() => window.__blobEvents.revoked === window.__blobEvents.created), "View replacement revokes detached attachment URLs promptly");
});

browserCheck("escaping, static errors, memory-only credentials and strict request options", async (page) => {
  await ready(page);
  await search(page, "hostile");
  await check(await page.locator("#messageList .message-text").textContent() === HOSTILE, "Message HTML stays literal text");
  await check(await page.locator("img, iframe, object").count() === 0 && await page.evaluate(() => window.__inlineExecuted === false), "Untrusted message and author cannot create active elements");
  await page.locator("#messageList .message-record summary").click();
  await check(await page.locator("#messageList .provenance-band").textContent().then((text) => text.includes(HOSTILE)), "Content version is also escaped");
  await search(page, "missing");
  await check(await page.locator("#resultsMeta").textContent().then((text) => text.includes("存在しないか")), "404 reveals no authorization distinction");
  mock.nextStatusCode = 401;
  await page.locator("#refreshStatus").click();
  await page.waitForFunction(() => document.querySelector("#authStatus").dataset.state === "error");
  await check(await page.locator("body").textContent().then((text) => !text.includes(ERROR_MARKER)), "Raw API error bodies are never displayed");
  await check(await page.locator("#messageList .message-card").count() === 0 && await page.locator("#clearToken").isDisabled(), "Current 401 clears the active session and all visible data");
  await check(await page.evaluate(() => window.__requestOptions.every((options) => options.credentials === "omit" && options.cache === "no-store" && options.mode === "same-origin" && options.redirect === "error" && options.referrerPolicy === "no-referrer")), "Authenticated requests preserve all fetch security guards");
});

browserCheck("mobile drawers, fullscreen thread, focus trap, Escape, resize and reduced motion", async (page) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.keyboard.press("Tab");
  await check(await page.evaluate(() => document.activeElement.classList.contains("skip-link") && getComputedStyle(document.activeElement).outlineStyle !== "none"), "Skip link has visible keyboard focus");
  await ready(page);
  await check(await page.locator("#navigationPane").isHidden() && await page.locator("#detailPane").isHidden(), "Mobile starts with one conversation surface");
  await check(await page.evaluate(() => document.querySelector("#navigationPane").inert && document.querySelector("#detailPane").inert && !document.querySelector("#searchFilters").open), "Hidden panels are inert and filters stay compact");
  await page.keyboard.press("Tab");
  await shot(page, "mobile-390", true);
  await page.locator("#openNavigation").click();
  await check(await page.locator("#navigationPane").getAttribute("aria-modal") === "true" && await page.locator("#navigationPane").getAttribute("role") === "dialog", "Drawer is a labeled modal dialog");
  await page.keyboard.press("Shift+Tab");
  await check(await page.evaluate(() => document.activeElement.id === "moreChannels"), "Drawer traps reverse Tab at its last visible action");
  await page.keyboard.press("Tab");
  await check(await page.evaluate(() => document.activeElement.id === "closeNavigation"), "Drawer wraps forward Tab to close action");
  await shot(page, "mobile-drawer-390");
  await page.keyboard.press("Escape");
  await check(await page.evaluate(() => document.activeElement.id === "openNavigation"), "Escape closes drawer and restores menu focus");
  await page.locator("#messageList .message-actions button").first().click();
  await page.waitForFunction(() => document.querySelector("#threadCount").textContent === "1");
  const bounds = await page.locator("#detailPane").boundingBox();
  await check(bounds.x === 0 && bounds.y === 0 && bounds.width === 390 && bounds.height === 844, "Thread inspector fills the mobile viewport");
  await check(await page.evaluate(() => document.querySelector(".investigation-pane").inert && document.querySelector(".session-bar").inert && !document.querySelector("#detailPane").inert), "Thread modal makes background inert, not its own controls");
  await page.keyboard.press("Shift+Tab");
  await check(await page.evaluate(() => document.activeElement.id === "refreshStatus"), "Thread trap includes the last status action");
  await page.keyboard.press("Tab");
  await check(await page.evaluate(() => document.activeElement.id === "closeThread"), "Thread focus returns to its close action");
  await shot(page, "mobile-thread-390");
  await page.keyboard.press("Escape");
  await check(await page.evaluate(() => document.activeElement.closest("#messageList") !== null && !document.querySelector(".investigation-pane").inert), "Thread Escape restores the timeline trigger and background");
  await page.locator("#openDetails").click();
  await page.keyboard.press("Control+k");
  await check(await page.evaluate(() => document.activeElement.id === "searchQuery" && !document.querySelector(".session-bar").inert), "Search shortcut exits the mobile modal before focusing search");
  await page.locator("#openNavigation").click();
  await page.locator("#moreChannels").click();
  await page.waitForFunction(() => document.querySelectorAll("#channelList button").length === 2);
  await page.locator("#channelList button").nth(1).click();
  await waitMessage(page, M.a2.id);
  await check(await page.evaluate(() => document.activeElement.id === "openNavigation" && document.querySelector("#navigationPane").inert), "Mobile channel choice closes drawer and restores focus");
  await page.locator("#openNavigation").click();
  await page.locator("#drawerScrim").click({ position: { x: 380, y: 400 } });
  await check(await page.locator("#navigationPane").isHidden(), "Drawer scrim dismisses only the owned drawer");
  await page.locator("#openDetails").click();
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.waitForFunction(() => !matchMedia("(max-width: 900px)").matches && document.querySelector("#detailPane").getAttribute("aria-modal") === null && !document.querySelector(".session-bar").inert);
  await check(await page.locator("#detailPane").getAttribute("aria-modal") === null && await page.evaluate(() => !document.querySelector(".session-bar").inert), "Resize removes modal and background-inert states");
  await page.setViewportSize({ width: 320, height: 740 });
  await page.waitForFunction(() => document.querySelector("#navigationPane").inert && document.querySelector("#detailPane").inert);
  await page.keyboard.press("Control+k");
  await check(await page.evaluate(() => document.activeElement.id === "searchQuery"), "Keyboard shortcut focuses archive search");
  await check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth && matchMedia("(prefers-reduced-motion: reduce)").matches), "Narrow mobile has no overflow and respects reduced motion");
  await shot(page, "mobile-320", true);
});
