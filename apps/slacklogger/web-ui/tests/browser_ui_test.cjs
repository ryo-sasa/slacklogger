"use strict";

// Synthetic-only supplementary browser checks. Parent executes explicitly:
// UI_TEST_ARTIFACT_DIR=<approved temp> [PLAYWRIGHT_MODULE_PATH=<installed module>]
// node --test apps/slacklogger/web-ui/tests/browser_ui_test.cjs
// Optional UI_TEST_BROWSER_EXECUTABLE, otherwise UI_TEST_BROWSER_CHANNEL=chrome.
// UI_TEST_BROWSER_ENGINE=webkit uses the installed WebKit instead of Chromium.
// No existing profile, dependency installation, real Slack, DB, or service access.
const assert = require("node:assert/strict");
const fs = require("node:fs/promises");
const http = require("node:http");
const path = require("node:path");
const { pathToFileURL } = require("node:url");
const { before, after, test } = require("node:test");

function installedPlaywright() {
  for (const name of [process.env.PLAYWRIGHT_MODULE_PATH, "playwright", "playwright-core"].filter(Boolean)) {
    try { return require(name); } catch { /* Only try already-installed modules. */ }
  }
  throw new Error("Installed Playwright required: set PLAYWRIGHT_MODULE_PATH. No checks skipped.");
}
const ROOT = path.resolve(__dirname, "..");
const ARTIFACTS = process.env.UI_TEST_ARTIFACT_DIR;
if (!ARTIFACTS || !path.isAbsolute(ARTIFACTS)) throw new Error("Set UI_TEST_ARTIFACT_DIR to an explicit approved absolute temporary directory.");
// UI_TEST_BROWSER_ENGINE=webkit runs the same checks in an installed WebKit.
const ENGINE = process.env.UI_TEST_BROWSER_ENGINE === "webkit" ? "webkit" : "chromium";
const playwright = installedPlaywright();
const uuid = (n) => `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
const W = { a: uuid(1), b: uuid(2) };
const C = { a: uuid(11), b: uuid(12) };
const HOSTILE = '<img src="https://external.invalid/track" onerror="window.__executed=true">';
// Synthetic boundary: M.old is older than it; the other synthetic messages are recent.
const CUT_TS = 1790816350;
const CUT_ISO = new Date(CUT_TS * 1000).toISOString().replace("Z", "000Z");
const AVATAR_GIF = Buffer.from("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7", "base64");
// One opaque red pixel, so that a screenshot shows where the emoji is.
const EMOJI_GIF = Buffer.from("R0lGODlhAQABAPAAAP8AAAAAACwAAAAAAQABAAACAkQBADs=", "base64");
function message(n, profile, text, ts, extra = {}) {
  return {
    id: uuid(n), workspace_id: W[profile], channel_id: C[profile],
    source: { team_id: "T_SYNTHETIC", channel_id: "C_SYNTHETIC", ts, thread_ts: null },
    author: { slack_user_id: "U_SYNTHETIC", display_name: `Synthetic author ${profile}` },
    body: { text, format: "slack_mrkdwn" }, thread: { parent_missing: false, stored_reply_count: 1 },
    files: [], state: "visible", content_version: "synthetic-v1", ...extra,
  };
}
const M = {
  old: message(101, "a", "Synthetic older A record", "1790816300.000001"),
  a: message(102, "a", "Synthetic private A record", "1790816400.000001"),
  b: message(103, "b", "Synthetic private B record", "1790816400.000001"),
  reply: message(104, "a", "Synthetic first reply", "1790816500.000001", { source: { team_id: "T_SYNTHETIC", channel_id: "C_SYNTHETIC", ts: "1790816500.000001", thread_ts: "1790816400.000001" } }),
  reply2: message(105, "a", "Synthetic second reply", "1790816600.000001"),
  newest: message(106, "a", "Synthetic newest A record", "1790816700.000001"),
  hostile: message(107, "a", HOSTILE, "1790816800.000001", { author: { slack_user_id: "U_SYNTHETIC", display_name: HOSTILE } }),
};
let browser, server, origin, csp, mock;
const results = [];
function fixture() {
  return { emoji: null, mentionViewer: false, mentionStatus: 200, mentionQueries: [], mentionEmpty: false, mentionMany: false, profile: null, loginProfile: "a", configStatus: 200, logoutStatus: 204, requests: [], unexpected: 0, replies: 1, newest: false, hostile: false, threadStatus: 200, timelineItems: null, corruptAvatar: null, meOverride: null, accountAvatarStatus: 200, corruptAccountAvatar: false, holds: new Map(), active: new Set(), userNames: null, pageSize: null, icon: "missing", searchItems: null };
}
function accountMe(profile) {
  return { id: uuid(profile === "a" ? 201 : 202), display_name: `Synthetic principal ${profile}`,
    workspaces: [{ id: W[profile], display_name: `Synthetic workspace ${profile}` }],
    slack_account: { workspace_id: W[profile], team_id: `T_SYNTHETIC_${profile}`, user_id: `U_SYNTHETIC_${profile}`,
      display_name: `Synthetic account ${profile}`, workspace_name: `Synthetic login workspace ${profile}`, avatar_available: true } };
}
const counts = (received, replied, median) => ({ received, replied, unreplied: received - replied, reply_seconds_median: median });
function mentionOverview(profile) {
  const people = mock.mentionEmpty ? [] : [
    { user_id: "UMENTIONANN", name: HOSTILE, ...counts(12, 9, 5400), broadcast: 3 },
    { user_id: `U_SYNTHETIC_${profile}`, name: "Synthetic own name", ...counts(4, 4, 45), broadcast: 0 },
    { user_id: "UMENTIONBEN", name: null, ...counts(2, 0, null), broadcast: null },
  ];
  if (!mock.mentionMany) return { me: `U_SYNTHETIC_${profile}`, people, totals: { ...counts(18, 13, 3600), broadcast_messages: 5, user_group_messages: 2, from_bots: 7 } };
  // A fuller synthetic table for the screenshots.
  const many = [[86, 71, 1500, 14], [64, 40, 9000, 14], [41, 39, 420, 9], [33, 30, 2700, 12], [27, 12, 90000, 6], [19, 19, 55, 14],
    [12, 9, 5400, 3], [8, 8, 300, 9], [5, 1, 172800, null], [2, 2, 1200, 4], [1, 0, null, 14], [0, 0, null, 2]]
    .map(([received, replied, median, broadcast], index) => ({ user_id: index === 3 ? `U_SYNTHETIC_${profile}` : `UMENTIONP${index}`,
      name: index === 3 ? "Synthetic own name" : `Synthetic person ${String.fromCharCode(65 + index)}`, ...counts(received, replied, median), broadcast }));
  return { me: `U_SYNTHETIC_${profile}`, people: many, totals: { ...counts(298, 231, 1800), broadcast_messages: 14, user_group_messages: 2, from_bots: 7 } };
}
// Synthetic Mondays ending at 2026-11-23, oldest first.
function mentionWeeks(received) {
  return received.map((count, index) => ({ week_start: new Date(Date.UTC(2026, 10, 23) - (received.length - 1 - index) * 7 * 86400000).toISOString().slice(0, 10), ...counts(count, Math.floor(count / 2), count ? 600 : null) }));
}
function mentionDetail(user) {
  const item = (member, text) => ({ posted_at: "2026-11-24T00:30:00Z", channel_name: text, channel_kind: member ? "public" : "private", member,
    sender_name: "Synthetic sender", ...(member ? { channel_id: C.a, message_id: M.a.id } : {}) });
  const unreplied = { unreplied: [item(true, "synthetic-open"), item(false, "synthetic-closed")], unreplied_total: 205 };
  if (mock.mentionMany) return { user_id: user, name: "Synthetic person A", summary: counts(86, 71, 1500),
    weeks: mentionWeeks(mock.mentionMany === "year" ? Array.from({ length: 53 }, (_, index) => (index * 7 + 3) % 23) : [9, 14, 6, 0, 11, 17, 22, 13, 8, 19, 25, 21]),
    channels: [["synthetic-open", 38, 35], ["synthetic-project-a", 24, 20], ["synthetic-closed", 13, 9], ["synthetic-project-b", 8, 6], ["synthetic-notice", 3, 1]]
      .map(([name, received, replied]) => ({ name, kind: "public", member: true, ...counts(received, replied, 600) })), ...unreplied };
  return { user_id: user, name: "Synthetic mentioned", summary: counts(3, 1, 600),
    weeks: mentionWeeks([0, 3]),
    channels: [{ name: "synthetic-open", kind: "public", member: true, ...counts(2, 1, 600) }, { name: "synthetic-closed", kind: "private", member: false, ...counts(1, 0, null) }],
    ...unreplied };
}
function hold(kind) {
  let arrive, release;
  const held = { arrived: new Promise((resolve) => { arrive = resolve; }), wait: new Promise((resolve) => { release = resolve; }) };
  Object.assign(held, { arrive, release });
  mock.holds.set(kind, held);
  mock.active.add(held);
  return held;
}
async function pause(kind) {
  const held = mock.holds.get(kind);
  if (!held) return;
  mock.holds.delete(kind);
  held.arrive();
  await held.wait;
  mock.active.delete(held);
}
async function arrived(held) {
  let timer;
  try {
    await Promise.race([held.arrived, new Promise((_, reject) => { timer = setTimeout(() => reject(new Error("Synthetic barrier timeout")), 7000); })]);
  } finally { clearTimeout(timer); }
}
function send(response, status, body, mime = "application/json") {
  if (response.destroyed) return;
  response.writeHead(status, { "Content-Type": `${mime}; charset=utf-8`, "Cache-Control": "no-store", "Content-Security-Policy": csp, "X-Content-Type-Options": "nosniff", "X-Robots-Tag": "noindex, nofollow", "Referrer-Policy": mime === "text/html" ? "same-origin" : "no-referrer" });
  response.end(Buffer.isBuffer(body) ? body : JSON.stringify(body));
}
const fail = (response, status) => send(response, status, { error: { code: "synthetic_error", message: "UNTRUSTED_SYNTHETIC_ERROR" } });
function parentMessage() { return { ...M.a, thread: { parent_missing: false, stored_reply_count: mock.replies } }; }
async function handle(request, response) {
  const url = new URL(request.url, origin);
  const assets = { "/": ["index.html", "text/html"], "/index.html": ["index.html", "text/html"], "/app.js": ["app.js", "application/javascript"], "/style.css": ["style.css", "text/css"], "/favicon.svg": ["favicon.svg", "image/svg+xml"], "/slack-mrkdwn.js": ["slack-mrkdwn.js", "application/javascript"], "/emoji-data.js": ["emoji-data.js", "application/javascript"] };
  if (assets[url.pathname] && request.method === "GET") {
    const [file, mime] = assets[url.pathname];
    const content = await fs.readFile(path.join(ROOT, file));
    return send(response, 200, content, mime);
  }
  if (url.pathname === "/favicon.ico") { response.writeHead(204); return response.end(); }
  // Record only routing and guard booleans, never raw headers, cookies or bodies.
  const entry = { method: request.method, path: url.pathname, hasQuery: Boolean(url.search), authorization: Boolean(request.headers.authorization), profile: mock.profile, navigation: request.headers["sec-fetch-mode"] === "navigate", document: request.headers["sec-fetch-dest"] === "document" };
  mock.requests.push(entry);
  if (url.pathname === "/auth/slack/config" && request.method === "GET") {
    await pause("config");
    if (mock.configStatus !== 200) return fail(response, mock.configStatus);
    return send(response, 200, { start: "/auth/slack/start", callback_url: `${origin}/auth/slack/callback`, finish: "/auth/slack/finish", complete: "/auth/slack/complete", logout: "/auth/slack/logout", completion: "http_only_cookie" });
  }
  if (["/auth/slack/start", "/auth/slack/logout"].includes(url.pathname) && request.method === "POST") {
    let bytes = 0;
    for await (const chunk of request) bytes += chunk.length;
    entry.emptyBody = bytes === 0;
    entry.sameOrigin = request.headers.origin === origin;
    entry.opaqueOrigin = request.headers.origin === "null";
    if (!entry.emptyBody || !entry.sameOrigin) return fail(response, 400);
    if (url.pathname.endsWith("/logout")) {
      await pause("logout");
      if (mock.logoutStatus !== 204) return fail(response, mock.logoutStatus);
      mock.profile = null; response.writeHead(204, { "Cache-Control": "no-store" }); return response.end();
    }
    // Synthetic native 303 finishes locally; never contact Slack.
    mock.profile = mock.loginProfile;
    response.writeHead(303, { Location: "/#account", "Cache-Control": "no-store" });
    return response.end();
  }
  if (url.pathname === "/api/v1/me" && request.method === "GET") {
    const profile = mock.profile;
    await pause("me");
    if (!profile) return fail(response, 401);
    // The server adds the flag only for a listed viewer.
    return send(response, 200, mock.meOverride || { ...accountMe(profile), ...(mock.mentionViewer ? { mention_stats: true } : {}) });
  }
  if (url.pathname === "/api/v1/me/avatar" && request.method === "GET" && !url.search) {
    const profile = mock.profile;
    await pause("accountAvatar");
    if (!profile) return fail(response, 401);
    if (mock.accountAvatarStatus !== 200) return fail(response, mock.accountAvatarStatus);
    return send(response, 200, mock.corruptAccountAvatar ? Buffer.from("not an image") : AVATAR_GIF, "image/gif");
  }
  const parts = url.pathname.split("/");
  if (parts[1] !== "api" || parts[2] !== "v1" || parts[3] !== "workspaces") { mock.unexpected++; return fail(response, 404); }
  const profile = mock.profile;
  if (!profile) return fail(response, 401);
  if (parts[4] !== W[profile]) { mock.unexpected++; return fail(response, 404); }
  if (parts[5] === "emoji" && parts.length === 6 && request.method === "GET" && !url.search) {
    await pause("emoji");
    return send(response, 200, mock.emoji?.list || { images: {}, aliases: {} });
  }
  if (parts[5] === "emoji" && parts.length === 7 && request.method === "GET" && !url.search) {
    entry.fetchSite = request.headers["sec-fetch-site"];
    if (parts[6] !== mock.emoji?.stored) return fail(response, 404);
    return send(response, 200, EMOJI_GIF, "image/gif");
  }
  if (parts[5] === "icon" && parts.length === 6 && request.method === "GET" && !url.search) {
    entry.fetchSite = request.headers["sec-fetch-site"];
    await pause("icon");
    if (mock.icon === "missing") return fail(response, 404);
    return send(response, 200, mock.icon === "corrupt" ? Buffer.from("not an image") : AVATAR_GIF, "image/gif");
  }
  if (parts[5] === "channels" && parts.length === 6 && request.method === "GET") {
    return send(response, 200, { items: [{ id: C[profile], workspace_id: W[profile], slack_channel_id: "C_SYNTHETIC", kind: "public", name: `synthetic-channel-${profile}` }], next_cursor: null });
  }
  if (parts[5] === "channels" && parts[6] === C[profile] && parts[7] === "messages" && parts.length === 8 && request.method === "GET") {
    const all = mock.timelineItems || (profile === "b" ? [M.b] : [parentMessage(), M.old, ...(mock.newest ? [M.newest] : []), ...(mock.hostile ? [M.hostile] : [])]);
    await pause("timeline");
    const names = mock.userNames ? { user_names: mock.userNames } : {};
    const tsOf = (item) => Number(item.source.ts);
    // Record only which window was requested, never raw values.
    if (url.searchParams.has("window")) {
      entry.timelineWindow = url.searchParams.get("window") === "older_than_90d" && !url.searchParams.has("from") ? "older" : "invalid";
      if (entry.timelineWindow !== "older") return fail(response, 400);
      return send(response, 200, { items: all.filter((item) => tsOf(item) < CUT_TS), next_cursor: null, cutoff: CUT_ISO, ...names });
    }
    if (url.searchParams.has("from")) {
      entry.timelineWindow = url.searchParams.get("from") === CUT_ISO ? "recent-exact" : "invalid";
      if (entry.timelineWindow !== "recent-exact") return fail(response, 400);
      const recent = all.filter((item) => tsOf(item) >= CUT_TS).sort((a, b) => tsOf(a) - tsOf(b));
      const offset = Number(url.searchParams.get("cursor") || 0), size = mock.pageSize || 50;
      return send(response, 200, { items: recent.slice(offset, offset + size), next_cursor: offset + size < recent.length ? String(offset + size) : null, ...names });
    }
    entry.timelineWindow = "unfiltered";
    return send(response, 200, { items: all, next_cursor: null, ...names });
  }
  if (parts[5] === "messages" && parts[7] === "thread" && parts.length === 8 && request.method === "GET") {
    if (mock.threadStatus !== 200) return fail(response, mock.threadStatus);
    return send(response, 200, { parent: parentMessage(), parent_missing: false, replies: { items: mock.replies === 1 ? [M.reply] : [M.reply2, M.reply], next_cursor: null }, ...(mock.userNames ? { user_names: mock.userNames } : {}) });
  }
  if (parts[5] === "messages" && parts[7] === "avatar" && parts.length === 8 && request.method === "GET"
      && [...Object.values(M), ...(mock.timelineItems || []), ...(mock.searchItems || [])].some((item) => item.id === parts[6] && item.workspace_id === W[profile])) {
    await pause("avatar");
    if (parts[6] === M.old.id) return fail(response, 404);
    return send(response, 200, parts[6] === mock.corruptAvatar ? Buffer.from("not an image") : AVATAR_GIF, "image/gif");
  }
  if (parts[5] === "files" && parts[7] === "content" && parts.length === 8 && request.method === "GET" && !url.search) {
    const content = ATTACHMENTS[parts[6]];
    if (!content) { mock.unexpected++; return fail(response, 404); }
    entry.fetchSite = request.headers["sec-fetch-site"];
    await pause("content");
    if (content.status) return fail(response, content.status);
    response.writeHead(200, { "Content-Type": content.type, "Content-Disposition": content.disposition, "Content-Length": content.body.length,
      "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff", "Content-Security-Policy": "default-src 'none'; sandbox", "Cross-Origin-Resource-Policy": "same-origin" });
    return response.end(content.body);
  }
  if (parts[5] === "status" && parts.length === 6 && request.method === "GET") return send(response, 200, { channel_count: 1, message_count: profile === "a" ? 2 : 1, pending_jobs: 0, semantic_ready: false, mode: "d0" });
  if (parts[5] === "search" && parts.length === 6 && request.method === "POST") {
    // Discard synthetic query bytes without retaining or logging them.
    for await (const _ of request) { /* Drain. */ }
    const found = mock.searchItems || [profile === "a" ? parentMessage() : M.b];
    return send(response, 200, { items: found.map((message) => ({ message, score: null })), next_cursor: null, executed_modes: ["literal"], partial: false });
  }
  const mentions = /^\/api\/v1\/workspaces\/([^/]+)\/mentions(?:\/([^/]+))?$/.exec(url.pathname);
  if (mentions && mock.profile && mentions[1] === W[mock.profile] && request.method === "GET") {
    mock.mentionQueries.push([mentions[2] || null, url.searchParams.get("from"), url.searchParams.get("to")]);
    await pause("mentions");
    if (mock.mentionStatus !== 200) return fail(response, mock.mentionStatus);
    return send(response, 200, mentions[2] ? mentionDetail(mentions[2]) : mentionOverview(mock.profile));
  }
  mock.unexpected++;
  return fail(response, 404);
}

before(async () => {
  csp = (await import(pathToFileURL(path.resolve(ROOT, "../../../deploy/cloudflare/worker.mjs")).href)).STATIC_CSP;
  await fs.mkdir(ARTIFACTS, { recursive: true });
  mock = fixture();
  server = http.createServer((request, response) => { handle(request, response).catch(() => { mock.unexpected++; fail(response, 500); }); });
  await new Promise((resolve, reject) => { server.once("error", reject); server.listen(0, "127.0.0.1", resolve); });
  origin = `http://127.0.0.1:${server.address().port}`;
  browser = await playwright[ENGINE].launch({ headless: true, ...(ENGINE === "webkit" ? {} : process.env.UI_TEST_BROWSER_EXECUTABLE ? { executablePath: process.env.UI_TEST_BROWSER_EXECUTABLE } : { channel: process.env.UI_TEST_BROWSER_CHANNEL || "chrome" }) });
});
after(async () => {
  for (const held of mock?.active || []) held.release();
  try { await browser?.close(); } finally {
    if (server) await new Promise((resolve) => { server.close(resolve); server.closeAllConnections(); });
  }
  await fs.writeFile(path.join(ARTIFACTS, "browser-checks.json"), JSON.stringify({ scope: "Synthetic-only supplementary UI checks; not Rust/DB/Slack integration", checks: results, ownedServerClosed: !server?.listening }, null, 2));
});

function browserCheck(name, run) {
  test(name, { concurrency: false, timeout: 45000 }, async () => {
    mock = fixture();
    const context = await browser.newContext({ viewport: { width: 1440, height: 1000 }, reducedMotion: "reduce", serviceWorkers: "block" });
    const page = await context.newPage();
    page.setDefaultTimeout(7000);
    let external = 0, pageErrors = 0, passed = false;
    page.on("pageerror", () => { pageErrors++; });
    await context.route("**/*", (route) => {
      const url = new URL(route.request().url());
      // Chromium's built-in PDF viewer loads its own pages; they never leave the browser.
      if (["chrome:", "chrome-extension:"].includes(url.protocol)) return route.continue();
      if (url.origin !== origin) { external++; return route.abort(); }
      return route.continue();
    });
    await page.addInitScript(() => {
      window.__executed = false;
      window.__guards = { storage: 0, aborts: 0, requests: [], csp: 0 };
      for (const name of ["getItem", "setItem", "removeItem", "clear"]) {
        const original = Storage.prototype[name];
        Storage.prototype[name] = function (...args) { window.__guards.storage++; return original.apply(this, args); };
      }
      document.addEventListener("securitypolicyviolation", () => { window.__guards.csp++; });
      const originalFetch = window.fetch.bind(window);
      window.fetch = (input, options = {}) => {
        window.__guards.requests.push({ credentials: options.credentials, cache: options.cache, mode: options.mode, redirect: options.redirect, bearer: new Headers(options.headers).has("authorization") });
        options.signal?.addEventListener("abort", () => { window.__guards.aborts++; }, { once: true });
        // One race test models a completion that has crossed the transport's
        // cancellation boundary. The app must still discard the stale result.
        if (window.__ignoreNextTimelineAbort && /\/channels\/[^/]+\/messages$/.test(new URL(String(input), location.href).pathname)) {
          window.__ignoreNextTimelineAbort = false;
          return originalFetch(input, { ...options, signal: undefined }).then(async (response) => {
            await response.clone().arrayBuffer();
            window.__lateTimelineReturned = true;
            return response;
          });
        }
        return originalFetch(input, options);
      };
      // Control only the 60-second live timer. Network timeout and rendering
      // timers retain their real scheduling; no dependency on Playwright Clock.
      const set = window.setTimeout.bind(window), clear = window.clearTimeout.bind(window);
      const refresh = new Map();
      let next = -1;
      window.setTimeout = (fn, delay, ...args) => {
        if (Number(delay) === 60000) { const id = next--; refresh.set(id, () => fn(...args)); return id; }
        return set(fn, delay, ...args);
      };
      window.clearTimeout = (id) => { if (!refresh.delete(id)) clear(id); };
      window.__refreshPending = () => refresh.size;
      window.__tickRefresh = () => { const callbacks = [...refresh.values()]; refresh.clear(); callbacks.forEach((fn) => fn()); };
    });
    try {
      await run(page);
      assert.equal(external, 0, "No external requests");
      assert.equal(pageErrors, 0, "No JavaScript errors");
      assert.equal(mock.unexpected, 0, "Only fixed synthetic API routes requested");
      assert.ok(mock.requests.every((request) => !request.authorization), "No Authorization header");
      const guards = await page.evaluate(() => ({ ...window.__guards, emptyStorage: localStorage.length === 0 && sessionStorage.length === 0 }));
      assert.equal(guards.storage, 0, "UI never uses browser storage");
      assert.ok(guards.emptyStorage, "Browser storage stays empty");
      assert.equal(guards.csp, 0, "UI works under strict static CSP");
      assert.ok(guards.requests.every((request) => request.credentials === "same-origin" && request.cache === "no-store" && request.mode === "same-origin" && request.redirect === "error" && !request.bearer), "Fetches use cookie-only guarded same-origin requests");
      passed = true;
    } catch (failure) {
      const line = String(failure.stack).match(/browser_ui_test\.cjs:\d+:\d+/)?.[0] || "browser action";
      // Do not serialize browser call logs, URLs, response bodies or request data.
      throw new Error(`${name}: ${failure instanceof assert.AssertionError ? failure.message : "action or barrier failed"} (${line})`);
    } finally {
      results.push({ name, passed, external, pageErrors, loginNavigation: mock.requests.find((request) => request.path === "/auth/slack/start") || null });
      for (const held of mock.active) held.release();
      await context.close();
    }
  });
}
async function visible(page, selector) { await page.locator(selector).waitFor({ state: "visible" }); }
async function waitMessage(page, id) { await visible(page, `#messageList [data-message-id="${id}"]`); }
// Messages after the boundary appear only after the recent window is opened, as in the UI.
async function openRecent(page, id) {
  await visible(page, "#recentBoundary");
  if ((await page.locator("#recentResults").textContent()) === "最近3か月のメッセージを表示") await page.locator("#recentResults").click();
  await waitMessage(page, id);
}
async function ready(page, profile = "a") { mock.profile = profile; await page.goto(origin); await openRecent(page, M[profile].id); }
async function confirm(page, profile = "a") { await visible(page, "#accountConfirmation"); await page.locator("#confirmAccount").click(); await openRecent(page, M[profile].id); }
async function visibility(page, value) {
  await page.evaluate((value) => {
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => value });
    document.dispatchEvent(new Event("visibilitychange"));
  }, value);
}
const archiveReads = () => mock.requests.filter((request) => request.path.startsWith("/api/v1/workspaces/"));
async function welcome(page) { await visible(page, "#welcomeView"); assert.ok(await page.locator("#archiveView").isHidden(), "Archive is hidden"); }
// Playwright's WebKit adds an inline style to take a screenshot, which the strict CSP check would count.
async function shot(page, name) { if (ENGINE !== "webkit") await page.screenshot({ path: path.join(ARTIFACTS, `${name}.png`), fullPage: true }); }
async function settle(page) { await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)))); }
const threadButton = (page) => page.locator(`#messageList [data-message-id="${M.a.id}"] [data-thread-button]`);
async function openThread(page) { await threadButton(page).click(); await visible(page, `#threadView [data-message-id="${M.reply.id}"]`); }
async function noPrivateDOM(page) {
  assert.equal(await page.locator(".message-card").count(), 0, "All private message and thread cards cleared");
  assert.equal(await page.locator(".message-avatar-image").count(), 0, "Session cleanup removes cached image elements");
  assert.equal(await page.locator(".account-avatar-image, .account-avatar").count(), 0, "Session cleanup removes account portraits and initials");
  assert.equal(await page.locator("#channelList button, #workspaceList button").count(), 0, "Private navigation cleared");
  assert.equal(await page.locator("#searchQuery").inputValue(), "", "Search input cleared");
  assert.ok(!(await page.locator("body").textContent()).includes("Synthetic principal"), "Private identity cleared");
  assert.ok(!(await page.locator("body").textContent()).includes("Synthetic account"), "Account name cleared");
  assert.ok(!(await page.locator("body").textContent()).includes("Synthetic login workspace"), "Account workspace cleared");
  for (const id of ["confirmationWorkspace", "principalWorkspace", "connectionWorkspace"]) assert.equal(await page.locator(`#${id}`).textContent(), "", "Login workspace values cleared");
  assert.ok(await page.locator("#connectionWorkspace").isHidden());
  for (const id of ["sessionToggle", "connectionBadge"]) assert.equal(await page.locator(`#${id}`).getAttribute("aria-label"), "ログイン状態を開く", "Accessible identity also cleared");
}

// Synthetic mention fixture: one ID with a server name, one with none.
const MENTIONED = message(108, "a", "Synthetic mention <@UMENTIONSRV|old label> and <@UMENTIONNONE>", "1790816900.000001");
browserCheck("mentions show server user_names and keep unknown IDs labelled", async (page) => {
  mock.timelineItems = [MENTIONED];
  mock.userNames = { UMENTIONSRV: "Server Name" };
  mock.profile = "a";
  await page.goto(origin);
  await openRecent(page, MENTIONED.id);
  const mentions = await page.locator(`[data-message-id="${MENTIONED.id}"] .message-mention`).allTextContents();
  assert.deepEqual(mentions, ["@Server Name", "@名前未取得"]);
});

browserCheck("mentions without user_names keep the existing unresolved label", async (page) => {
  mock.timelineItems = [MENTIONED];
  mock.profile = "a";
  await page.goto(origin);
  await openRecent(page, MENTIONED.id);
  const mentions = await page.locator(`[data-message-id="${MENTIONED.id}"] .message-mention`).allTextContents();
  assert.deepEqual(mentions, ["@名前未取得", "@名前未取得"]);
});

browserCheck("welcome loading, unavailable and explicit retry", async (page) => {
  mock.configStatus = 503;
  const config = hold("config");
  await page.goto(origin);
  await arrived(config);
  await welcome(page);
  assert.ok(await page.locator("#loginButton").isDisabled(), "Loading cannot start login");
  const loadingText = await page.locator("#welcomeStatus").textContent();
  assert.ok(loadingText.trim(), "Loading state is explained");
  config.release();
  await page.waitForFunction((loading) => document.querySelector("#welcomeStatus").textContent !== loading && !document.querySelector("#retrySession").disabled, loadingText);
  await visible(page, "#retrySession");
  assert.ok(await page.locator("#loginButton").isDisabled(), "Unavailable config cannot start login");
  mock.configStatus = 200;
  await page.locator("#retrySession").click();
  await page.waitForFunction(() => !document.querySelector("#loginButton").disabled);
  await welcome(page);
  const card = await page.locator(".welcome-login").boundingBox();
  assert.ok(card.width <= 380 && Math.abs(card.x + card.width / 2 - 720) <= 1, "Compact login card is centered on desktop");
  assert.equal(await page.locator("#welcomeView h1").textContent(), "SlackLogger");
  assert.equal(await page.locator("#welcomeView footer, .welcome-intro, .welcome-features").count(), 0, "Welcome has no explanation block or footer");
  await shot(page, "welcome-desktop");
  await page.setViewportSize({ width: 390, height: 844 });
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Welcome fits mobile width");
  const mobileCard = await page.locator(".welcome-login").boundingBox();
  assert.ok(Math.abs(mobileCard.x + mobileCard.width / 2 - 195) <= 1, "Mobile login card remains centered");
  await shot(page, "welcome-mobile");
});

browserCheck("native empty login form navigates through local synthetic 303", async (page) => {
  await page.goto(origin);
  await page.waitForFunction(() => !document.querySelector("#loginButton").disabled);
  assert.equal(await page.locator("#loginForm input, #loginForm textarea, #loginForm select, #loginForm [name]").count(), 0, "Login has no successful secret controls");
  assert.equal(await page.locator("#loginForm").getAttribute("method").then((value) => value.toLowerCase()), "post");
  assert.equal(await page.locator("#loginForm").getAttribute("action"), "/auth/slack/start");
  await page.locator("#welcomeHeading").focus();
  await page.keyboard.press("Tab");
  assert.equal(await page.evaluate(() => document.activeElement.id), "loginButton", "Heading focus leads directly to login");
  await Promise.all([page.waitForNavigation(), page.keyboard.press("Enter")]);
  await confirm(page);
  const start = mock.requests.find((entry) => entry.path === "/auth/slack/start");
  assert.ok(start?.navigation && start.document && start.emptyBody && start.sameOrigin && !start.hasQuery, "Native empty same-origin POST, not fetch or query login");
  assert.ok(await page.locator("#welcomeView").isHidden(), "Only authenticated viewer displayed");
});

browserCheck("login account confirmation gates every archive read and shows verified identity", async (page) => {
  await page.goto(origin);
  await page.waitForFunction(() => !document.querySelector("#loginButton").disabled);
  await Promise.all([page.waitForNavigation(), page.locator("#loginButton").click()]);
  await visible(page, "#accountConfirmation");
  await welcome(page);
  assert.equal(new URL(page.url()).hash, "#account");
  assert.equal(archiveReads().length, 0, "No channel, message, status or message-avatar read before confirmation");
  assert.equal(await page.locator("#archiveView").getAttribute("inert"), "");
  assert.equal(await page.locator(".message-card, #workspaceList button, #channelList button").count(), 0);
  assert.equal(await page.locator("#confirmationName").textContent(), "Synthetic account a");
  assert.equal(await page.locator("#accountConfirmation .account-workspace dt").textContent(), "ワークスペース");
  assert.equal(await page.locator("#confirmationWorkspace").evaluate((node) => node.tagName), "DD");
  assert.equal(await page.locator("#confirmationWorkspace").textContent(), "Synthetic login workspace a");
  assert.ok(!(await page.locator("body").textContent()).includes("Synthetic principal"), "Legacy principal label is not presented as Slack identity");
  assert.ok(await page.locator("#loginForm").isHidden());
  assert.equal(await page.locator("#confirmAccount").textContent(), "このアカウントで開く");
  assert.equal(await page.locator("#switchAccountConfirmation").textContent(), "別のアカウントでログイン");
  await page.waitForFunction(() => document.querySelector("#confirmationAvatar img")?.classList.contains("is-loaded"));
  const portrait = page.locator("#confirmationAvatar img");
  assert.equal(await portrait.getAttribute("src"), "/api/v1/me/avatar");
  assert.equal(await portrait.getAttribute("alt"), "");
  await shot(page, "account-confirmation-desktop");
  await page.setViewportSize({ width: 320, height: 740 });
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Confirmation fits narrow mobile width");
  await shot(page, "account-confirmation-mobile");
  await confirm(page);
  assert.equal(new URL(page.url()).hash, "", "Only confirmation consumes fixed account fragment");
  assert.equal(await page.locator("#confirmationAvatar img").count(), 0);
  assert.equal(await page.locator("#confirmationName").textContent(), "");
  await page.setViewportSize({ width: 1440, height: 1000 });
  assert.equal(await page.locator("#connectionName").textContent(), "Synthetic account a");
  assert.equal(await page.locator("#connectionWorkspace").textContent(), "ワークスペース: Synthetic login workspace a");
  assert.ok(await page.locator("#connectionWorkspace").isVisible());
  assert.equal(await page.locator("#sessionToggle").getAttribute("aria-label"), "ログイン状態を開く: Synthetic account a / ワークスペース: Synthetic login workspace a");
  await page.locator("#connectionBadge").click();
  assert.equal(await page.locator("#principalName").textContent(), "Synthetic account a");
  assert.equal(await page.locator("#sessionDialog .account-workspace dt").textContent(), "ワークスペース");
  assert.equal(await page.locator("#principalWorkspace").textContent(), "Synthetic login workspace a");
  assert.equal(await page.locator("#sessionAvatar img").getAttribute("src"), "/api/v1/me/avatar");
  assert.ok(mock.requests.filter((request) => request.path === "/api/v1/me/avatar").every((request) => !request.hasQuery && request.method === "GET"));
  await page.reload();
  await openRecent(page, M.a.id);
  assert.ok(await page.locator("#accountConfirmation").isHidden(), "Root reload resumes existing session");
});

browserCheck("workspace labels fall back to the matching verified workspace or an explicit Slack ID", async (page) => {
  mock.profile = "a"; mock.timelineItems = [parentMessage()];
  for (const [index, name] of [undefined, null, "", "   ", "T_SYNTHETIC_a"].entries()) {
    mock.meOverride = accountMe("a"); mock.meOverride.slack_account.workspace_name = name;
    const reads = archiveReads().length;
    await page.goto(`${origin}/?workspace-fallback=${index}#account`); await visible(page, "#accountConfirmation");
    assert.equal(await page.locator("#confirmationWorkspace").textContent(), "Synthetic workspace a");
    assert.equal(archiveReads().length, reads, "Name fallback does not bypass confirmation");
    await confirm(page);
    await visible(page, `#messageList [data-message-id="${M.a.id}"] .message-avatar-image.is-loaded`);
    await page.locator("#sessionToggle").click();
    assert.equal(await page.locator("#principalWorkspace").textContent(), "Synthetic workspace a");
    assert.equal(await page.locator("#connectionWorkspace").textContent(), "ワークスペース: Synthetic workspace a");
  }
  mock.meOverride = accountMe("a"); mock.meOverride.slack_account.workspace_name = null;
  mock.meOverride.workspaces = [{ id: W.b, display_name: "Synthetic wrong workspace b" }];
  let reads = archiveReads().length;
  await page.goto(`${origin}/?workspace-fallback=unrelated#account`); await visible(page, "#accountConfirmation");
  assert.equal(await page.locator("#confirmationWorkspace").textContent(), "Slack ID: T_SYNTHETIC_a", "An unrelated workspace is never the account label");
  assert.equal(archiveReads().length, reads);
  mock.meOverride.workspaces = [];
  reads = archiveReads().length;
  await page.goto(`${origin}/?workspace-fallback=missing#account`); await visible(page, "#accountConfirmation");
  assert.equal(await page.locator("#confirmationWorkspace").textContent(), "Slack ID: T_SYNTHETIC_a");
  await page.locator("#confirmAccount").click(); await visible(page, "#archiveView"); await page.locator("#sessionToggle").click();
  assert.equal(await page.locator("#principalWorkspace").textContent(), "Slack ID: T_SYNTHETIC_a");
  assert.equal(await page.locator("#connectionWorkspace").textContent(), "ワークスペース: Slack ID: T_SYNTHETIC_a");
  assert.equal(archiveReads().length, reads, "Identity remains available without readable workspaces");
});

browserCheck("confirmation removes only the fixed fragment and preserves path and query", async (page) => {
  mock.profile = "a";
  await page.goto(`${origin}/index.html?view=synthetic#account`);
  await confirm(page);
  assert.equal(new URL(page.url()).pathname, "/index.html");
  assert.equal(new URL(page.url()).search, "?view=synthetic");
  assert.equal(new URL(page.url()).hash, "");
  await page.goto(`${origin}/#other`);
  await openRecent(page, M.a.id);
  assert.equal(new URL(page.url()).hash, "#other", "Unrelated fragment is not consumed");
});

browserCheck("missing or malformed Slack account fails closed and retries without legacy fallback", async (page) => {
  mock.profile = "a";
  const base = accountMe("a");
  for (const [index, account] of [undefined, null, {}, { ...base.slack_account, display_name: " " },
    { ...base.slack_account, workspace_name: 123 }, { ...base.slack_account, workspace_id: "../outside" },
    { ...base.slack_account, team_id: "" }, { ...base.slack_account, user_id: null }, { ...base.slack_account, avatar_available: "true" }].entries()) {
    mock.meOverride = { ...base, slack_account: account };
    const reads = archiveReads().length;
    await page.goto(`${origin}/?invalid=${index}#account`);
    await visible(page, "#retrySession");
    await welcome(page); await noPrivateDOM(page);
    assert.ok(await page.locator("#accountConfirmation").isHidden());
    assert.ok(await page.locator("#confirmAccount").isDisabled());
    assert.equal(archiveReads().length, reads);
  }
  mock.meOverride = null;
  await page.locator("#retrySession").click();
  await visible(page, "#accountConfirmation");
  assert.equal(archiveReads().length, 0, "Recovery still requires explicit confirmation");
  await confirm(page);
});

browserCheck("own portrait unavailable missing or corrupt retains initials without retry", async (page) => {
  mock.profile = "a";
  for (const mode of ["unavailable", "missing", "corrupt"]) {
    mock.meOverride = accountMe("a"); mock.meOverride.slack_account.avatar_available = mode !== "unavailable";
    mock.accountAvatarStatus = mode === "missing" ? 404 : 200; mock.corruptAccountAvatar = mode === "corrupt";
    const before = mock.requests.filter((request) => request.path === "/api/v1/me/avatar").length;
    await page.goto(`${origin}/?portrait=${mode}#account`);
    await visible(page, "#accountConfirmation");
    await page.waitForFunction(() => !document.querySelector("#confirmationAvatar img"));
    assert.equal(await page.locator("#confirmationAvatar").textContent(), "Sy");
    await settle(page);
    assert.equal(mock.requests.filter((request) => request.path === "/api/v1/me/avatar").length - before, mode === "unavailable" ? 0 : 1);
    assert.equal(archiveReads().length, 0);
  }
});

browserCheck("switch from confirmation clears identity immediately and offers only user-operated Slack sign-in", async (page) => {
  mock.profile = "a";
  await page.goto(`${origin}/#account`);
  await visible(page, "#accountConfirmation");
  const pending = hold("logout");
  await page.locator("#switchAccountConfirmation").click();
  await arrived(pending);
  await welcome(page); await noPrivateDOM(page);
  assert.ok(await page.locator("#loginButton").isDisabled());
  assert.ok(await page.locator("#switchGuide").isHidden(), "Guide waits for confirmed server revocation");
  assert.equal(archiveReads().length, 0);
  pending.release();
  await visible(page, "#switchGuide");
  await page.waitForFunction(() => !document.querySelector("#loginButton").disabled);
  assert.equal(mock.profile, null);
  assert.equal(await page.locator("#switchGuide p").textContent(), "Slackのサインイン画面でアカウントを切り替えてから、再ログインしてください。");
  const link = page.locator("#switchGuide a");
  assert.equal(await link.getAttribute("href"), "https://slack.com/signin");
  assert.equal(await link.getAttribute("target"), "_blank");
  assert.equal(await link.getAttribute("rel"), "noopener noreferrer");
  assert.equal(page.context().pages().length, 1, "Switching does not open a popup");
  assert.equal(await page.locator("#loginForm").count(), 1, "Same native login form is reused");
  const meReads = mock.requests.filter((request) => request.path === "/api/v1/me").length;
  await visibility(page, "hidden"); await visibility(page, "visible");
  await page.waitForFunction(() => !document.querySelector("#loginButton").disabled);
  assert.equal(mock.requests.filter((request) => request.path === "/api/v1/me").length, meReads, "Switch help survives visibility without restoring old account");
  await visible(page, "#switchGuide");
  mock.loginProfile = "b";
  await Promise.all([page.waitForNavigation(), page.locator("#loginButton").click()]);
  await visible(page, "#accountConfirmation");
  assert.equal(await page.locator("#confirmationName").textContent(), "Synthetic account b");
  assert.equal(await page.locator("#confirmationWorkspace").textContent(), "Synthetic login workspace b");
  assert.equal(archiveReads().length, 0);
  await confirm(page, "b");
  assert.equal(await page.locator("#connectionWorkspace").textContent(), "ワークスペース: Synthetic login workspace b");
  assert.ok(!(await page.locator("body").textContent()).includes("Synthetic account a"));
  assert.ok(!(await page.locator("body").textContent()).includes("Synthetic login workspace a"));
});

browserCheck("session-dialog switch preserves intent through uncertain logout config failures and visibility", async (page) => {
  for (const status of [200, 401, 503]) {
    mock.meOverride = null; mock.configStatus = 200; mock.logoutStatus = status;
    await ready(page); await openThread(page);
    await page.locator("#sessionToggle").click();
    await page.locator("#switchAccountSession").click();
    await visible(page, "#retryLogout"); await noPrivateDOM(page);
    assert.equal(mock.profile, "a");
    assert.ok(await page.locator("#switchGuide").isHidden());
    const reads = mock.requests.length;
    await visibility(page, "hidden"); await visibility(page, "visible"); await settle(page);
    assert.equal(mock.requests.length, reads, "Uncertain logout cannot revalidate or restore a session");
    assert.ok(await page.locator("#loginButton").isDisabled());
    mock.logoutStatus = 204; mock.configStatus = 503;
    await page.locator("#retryLogout").click();
    await visible(page, "#retrySession"); await visible(page, "#switchGuide");
    assert.equal(mock.profile, null); await noPrivateDOM(page);
    mock.configStatus = 200;
    const meReads = mock.requests.filter((request) => request.path === "/api/v1/me").length;
    await page.locator("#retrySession").click();
    await page.waitForFunction(() => !document.querySelector("#loginButton").disabled);
    assert.equal(mock.requests.filter((request) => request.path === "/api/v1/me").length, meReads);
    await visible(page, "#switchGuide"); await noPrivateDOM(page);
  }
});

browserCheck("same account visibility preserves pending or completed confirmation across metadata and scope changes", async (page) => {
  mock.profile = "a";
  await page.goto(`${origin}/#account`); await visible(page, "#accountConfirmation");
  await visibility(page, "hidden");
  mock.meOverride = accountMe("a"); mock.meOverride.workspaces = [];
  mock.meOverride.slack_account.display_name = "Synthetic account renamed";
  await visibility(page, "visible"); await visible(page, "#accountConfirmation");
  assert.equal(await page.locator("#confirmationName").textContent(), "Synthetic account renamed");
  assert.equal(archiveReads().length, 0, "Pending confirmation survives same-identity grant changes");
  await visibility(page, "hidden"); mock.meOverride = null;
  await visibility(page, "visible"); await confirm(page);
  await visibility(page, "hidden");
  mock.meOverride = accountMe("a"); mock.meOverride.slack_account.workspace_name = "Synthetic renamed login workspace";
  await visibility(page, "visible"); await openRecent(page, M.a.id);
  assert.ok(await page.locator("#accountConfirmation").isHidden(), "Confirmed same identity stays confirmed");
  assert.equal(await page.locator("#principalWorkspace").textContent(), "Synthetic renamed login workspace");
  assert.equal(await page.locator("#connectionWorkspace").textContent(), "ワークスペース: Synthetic renamed login workspace");
  await visibility(page, "hidden"); mock.meOverride.workspaces = []; mock.meOverride.slack_account.workspace_name = null;
  await visibility(page, "visible"); await visible(page, "#archiveView");
  assert.ok(await page.locator("#accountConfirmation").isHidden(), "Scope changes alone do not change account confirmation");
  assert.equal(await page.locator(".message-card").count(), 0, "Removed scope clears previous archive");
  assert.equal(await page.locator("#principalWorkspace").textContent(), "Slack ID: T_SYNTHETIC_a", "Missing refreshed names do not reuse the previous workspace");
  assert.equal(await page.locator("#connectionWorkspace").textContent(), "ワークスペース: Slack ID: T_SYNTHETIC_a");
});

browserCheck("every principal workspace team and user identity change requires renewed confirmation", async (page) => {
  for (const field of ["principal", "workspace_id", "team_id", "user_id"]) {
    mock.meOverride = null; await ready(page);
    // Finish the lazy avatar request of the confirmed view before counting.
    await visible(page, `#messageList [data-message-id="${M.a.id}"] .message-avatar-image.is-loaded`);
    await visibility(page, "hidden");
    const reads = archiveReads().length;
    mock.meOverride = accountMe("a");
    if (field === "principal") mock.meOverride.id = uuid(299);
    else mock.meOverride.slack_account[field] = field === "workspace_id" ? W.b : `CHANGED_${field}`;
    await visibility(page, "visible"); await visible(page, "#accountConfirmation");
    await welcome(page);
    assert.equal(archiveReads().length, reads, `${field} change gates archive requests`);
    assert.equal(await page.locator(".message-card, #workspaceList button, #channelList button").count(), 0);
    assert.ok(!(await page.locator("body").textContent()).includes(M.a.body.text));
  }
  mock.meOverride = null; await ready(page);
  await visible(page, `#messageList [data-message-id="${M.a.id}"] .message-avatar-image.is-loaded`);
  await visibility(page, "hidden"); mock.profile = "b";
  const reads = archiveReads().length;
  await visibility(page, "visible"); await visible(page, "#accountConfirmation");
  assert.equal(await page.locator("#confirmationName").textContent(), "Synthetic account b");
  assert.equal(archiveReads().length, reads);
  assert.ok(!(await page.locator("body").textContent()).includes("Synthetic account a"));
  await confirm(page, "b");
});

browserCheck("revalidation failure and persisted restore retain the account confirmation boundary", async (page) => {
  await ready(page);
  await visible(page, `#messageList [data-message-id="${M.a.id}"] .message-avatar-image.is-loaded`);
  await visibility(page, "hidden");
  mock.meOverride = { ...accountMe("a"), slack_account: null };
  const reads = archiveReads().length;
  await visibility(page, "visible"); await visible(page, "#retrySession");
  await noPrivateDOM(page);
  mock.profile = "b"; mock.meOverride = null;
  await page.locator("#retrySession").click(); await visible(page, "#accountConfirmation");
  assert.equal(archiveReads().length, reads, "Failed revalidation does not forget previous account identity");
  assert.equal(await page.locator("#confirmationName").textContent(), "Synthetic account b");
  await page.evaluate(() => {
    window.dispatchEvent(new PageTransitionEvent("pagehide", { persisted: true }));
    window.dispatchEvent(new PageTransitionEvent("pageshow", { persisted: true }));
  });
  await visible(page, "#accountConfirmation");
  assert.equal(archiveReads().length, reads, "Persisted restore preserves pending confirmation");
  await confirm(page, "b");
  // Message visibility precedes its lazy image request. Finish that old-account
  // request before counting requests made by the persisted identity recheck.
  await visible(page, `#messageList [data-message-id="${M.b.id}"] .message-avatar-image.is-loaded`);
  mock.profile = "a";
  const confirmedReads = archiveReads().length;
  await page.evaluate(() => {
    window.dispatchEvent(new PageTransitionEvent("pagehide", { persisted: true }));
    window.dispatchEvent(new PageTransitionEvent("pageshow", { persisted: true }));
  });
  await visible(page, "#accountConfirmation");
  assert.equal(archiveReads().length, confirmedReads, "Persisted restore compares full prior identity before archive reads");
  assert.equal(await page.locator("#confirmationName").textContent(), "Synthetic account a");
});

browserCheck("account metadata stays literal and ignores response-supplied portrait URLs", async (page) => {
  mock.profile = "a"; mock.meOverride = accountMe("a");
  Object.assign(mock.meOverride.slack_account, { display_name: HOSTILE, workspace_name: HOSTILE,
    avatar_url: "https://external.invalid/track", image_72: "//external.invalid/track" });
  await page.goto(`${origin}/#account`); await visible(page, "#accountConfirmation");
  assert.equal(await page.locator("#confirmationName").textContent(), HOSTILE);
  assert.equal(await page.locator("#confirmationWorkspace").textContent(), HOSTILE);
  assert.equal(await page.locator("#confirmationAvatar img").getAttribute("src"), "/api/v1/me/avatar");
  assert.equal(await page.locator("#accountConfirmation img:not(.account-avatar-image), [onerror], script[src^='https:']").count(), 0);
  await confirm(page); await page.locator("#sessionToggle").click();
  assert.equal(await page.locator("#principalName").textContent(), HOSTILE);
  assert.equal(await page.locator("#principalWorkspace").textContent(), HOSTILE);
  assert.equal(await page.locator("#connectionName").textContent(), HOSTILE);
  assert.equal(await page.locator("#connectionWorkspace").textContent(), `ワークスペース: ${HOSTILE}`);
  assert.equal(await page.locator("#principalName img, #principalWorkspace img, #connectionBadge img").count(), 0);
  assert.equal(await page.evaluate(() => window.__executed), false);
});

browserCheck("late own portrait events cannot restore a switched or suspended account", async (page) => {
  mock.profile = "a";
  const image = hold("accountAvatar");
  await page.goto(`${origin}/#account`, { waitUntil: "domcontentloaded" });
  await arrived(image); await visible(page, "#accountConfirmation");
  assert.equal(await page.locator("#confirmationAvatar img").evaluate((node) => getComputedStyle(node).opacity), "0");
  await page.evaluate(() => { window.__oldPortrait = document.querySelector("#confirmationAvatar img"); });
  await visibility(page, "hidden");
  assert.equal(await page.locator(".account-avatar-image").count(), 0);
  await page.evaluate(() => window.__oldPortrait.dispatchEvent(new Event("load")));
  assert.equal(await page.evaluate(() => window.__oldPortrait.classList.contains("is-loaded")), false, "Stale epoch cannot reveal old portrait");
  image.release();
  const switchedImage = hold("accountAvatar");
  await visibility(page, "visible"); await arrived(switchedImage); await visible(page, "#accountConfirmation");
  await page.evaluate(() => { window.__oldPortrait = document.querySelector("#confirmationAvatar img"); });
  await page.locator("#switchAccountConfirmation").click();
  await visible(page, "#switchGuide"); await noPrivateDOM(page);
  switchedImage.release();
  await page.evaluate(() => { window.__oldPortrait?.dispatchEvent(new Event("load")); window.__oldPortrait?.dispatchEvent(new Event("error")); });
  await settle(page); await noPrivateDOM(page);
  assert.equal(await page.evaluate(() => window.__oldPortrait?.classList.contains("is-loaded") || false), false);
});

browserCheck("me gate, desktop channels, chronological timeline and thread", async (page) => {
  mock.profile = "a";
  const me = hold("me");
  await page.goto(origin);
  await arrived(me);
  await welcome(page);
  assert.equal(await page.locator(".message-card").count(), 0, "No private view before me succeeds");
  for (const id of ["confirmationWorkspace", "principalWorkspace", "connectionWorkspace"]) assert.equal(await page.locator(`#${id}`).textContent(), "", "No workspace asserted before verified identity");
  assert.equal(mock.requests.filter((request) => request.path.endsWith("/avatar")).length, 0, "No image requests before authenticated view");
  me.release();
  await openRecent(page, M.a.id);
  assert.ok((await page.locator("#channelList").textContent()).includes("synthetic-channel-a"));
  assert.deepEqual(await page.locator("#messageList .message-card").evaluateAll((cards) => cards.map((card) => card.dataset.messageId)), [M.old.id, M.a.id]);
  await openThread(page);
  assert.equal(await page.locator("#threadView .message-card").count(), 2);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Desktop does not overflow");
  assert.ok(await page.locator("#openNavigation").isHidden() && await page.locator("#closeNavigation").isHidden(), "Mobile-only controls stay hidden on desktop");
  await shot(page, "archive-desktop");
});

browserCheck("server logout wipes scope A before scope B login", async (page) => {
  await ready(page);
  await openThread(page);
  await page.locator("#searchQuery").evaluate((node) => { node.value = "synthetic query"; });
  await page.locator("#sessionToggle").click();
  await page.locator("#clearToken").click();
  await welcome(page);
  await noPrivateDOM(page);
  assert.equal(await page.evaluate(() => document.activeElement.id), "welcomeHeading", "Logout restores focus to the retained heading");
  const logout = mock.requests.find((entry) => entry.path === "/auth/slack/logout");
  assert.ok(logout?.method === "POST" && logout.emptyBody && logout.sameOrigin, "Logout is a server-side empty POST");
  mock.loginProfile = "b";
  await page.waitForFunction(() => !document.querySelector("#loginButton").disabled);
  assert.ok(await page.locator("#switchGuide").isHidden(), "Regular logout does not show switch instructions");
  await Promise.all([page.waitForNavigation(), page.locator("#loginButton").click()]);
  await confirm(page, "b");
  assert.equal(await page.locator("#messageList .message-card").count(), 1);
  assert.ok(!(await page.locator("body").textContent()).includes(M.a.body.text), "Old scope never remains in DOM");
});

browserCheck("401 clears private state, aborts reads and rejects a late timeline", async (page) => {
  await ready(page);
  const late = hold("timeline");
  await page.waitForFunction(() => window.__refreshPending() > 0);
  await page.evaluate(() => { window.__ignoreNextTimelineAbort = true; window.__tickRefresh(); });
  await arrived(late);
  mock.threadStatus = 401;
  // Quiet refresh retains the existing card while the head-page read is held.
  await threadButton(page).click();
  await welcome(page);
  await noPrivateDOM(page);
  late.release();
  await page.waitForFunction(() => window.__lateTimelineReturned === true);
  await settle(page);
  await noPrivateDOM(page);
  assert.ok(await page.evaluate(() => window.__guards.aborts > 0), "Outstanding reads were aborted");
  assert.ok(!(await page.locator("body").textContent()).includes("UNTRUSTED_SYNTHETIC_ERROR"), "Raw errors are not rendered");
});

browserCheck("unconfirmed logout stays private and requires successful server retry", async (page) => {
  for (const status of [200, 401, 503]) {
    mock.logoutStatus = status;
    await ready(page);
    await page.locator("#sessionToggle").click();
    await page.locator("#clearToken").click();
    await visible(page, "#retryLogout");
    await welcome(page);
    await noPrivateDOM(page);
    assert.equal(mock.profile, "a", "Failed mock logout retains server-side session");
    assert.ok(await page.locator("#loginButton").isDisabled(), "Uncertain logout does not offer account switch");
    assert.ok(!(await page.locator("#welcomeStatus").textContent()).includes("ログアウトしました。"), "Only confirmed revocation claims success");
    mock.logoutStatus = 204;
    await page.locator("#retryLogout").click();
    await page.waitForFunction(() => !document.querySelector("#loginButton").disabled);
    assert.equal(mock.profile, null);
    await noPrivateDOM(page);
  }
});

browserCheck("persisted pageshow revalidates session before revealing private DOM", async (page) => {
  await ready(page);
  mock.profile = null;
  const me = hold("me");
  // Deterministic lifecycle event check; does not claim actual browser cache use.
  await page.evaluate(() => {
    window.dispatchEvent(new PageTransitionEvent("pagehide", { persisted: true }));
    window.dispatchEvent(new PageTransitionEvent("pageshow", { persisted: true }));
  });
  await arrived(me);
  await welcome(page);
  await noPrivateDOM(page);
  me.release();
  await page.waitForFunction(() => !document.querySelector("#loginButton").disabled);
  await noPrivateDOM(page);
});

browserCheck("controlled 60-second refresh updates counts and appends new messages below", async (page) => {
  await ready(page);
  await openThread(page);
  mock.replies = 2;
  mock.newest = true;
  await page.waitForFunction(() => window.__refreshPending() > 0);
  await page.evaluate(() => window.__tickRefresh());
  await openRecent(page, M.newest.id);
  await visible(page, `#threadView [data-message-id="${M.reply2.id}"]`);
  assert.ok((await threadButton(page).textContent()).includes("2"), "Timeline thread count refreshed");
  assert.equal(await page.locator("#threadCount").textContent(), "2");
  assert.equal(await page.locator("#messageList .message-card").last().getAttribute("data-message-id"), M.newest.id);
  await page.evaluate(() => {
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => "hidden" });
    Object.defineProperty(navigator, "onLine", { configurable: true, get: () => false });
    document.dispatchEvent(new Event("visibilitychange"));
    window.dispatchEvent(new Event("offline"));
  });
  const reads = mock.requests.length;
  await page.evaluate(() => window.__tickRefresh());
  await settle(page);
  assert.equal(mock.requests.length, reads, "Hidden/offline refresh waits");
  mock.replies = 1;
  await page.evaluate(() => {
    delete document.visibilityState;
    delete navigator.onLine;
    document.dispatchEvent(new Event("visibilitychange"));
    window.dispatchEvent(new Event("online"));
  });
  await page.waitForFunction(() => document.querySelector("#threadCount").textContent === "1");
});

browserCheck("mobile overflow, labeled modal and keyboard focus restoration", async (page) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await ready(page);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Mobile does not overflow");
  await shot(page, "archive-mobile");
  await page.locator("#openNavigation").click();
  assert.equal(await page.locator("#navigationPane").getAttribute("role"), "dialog");
  assert.equal(await page.locator("#navigationPane").getAttribute("aria-modal"), "true");
  assert.ok(await page.locator("#navigationPane").getAttribute("aria-label"), "Dialog has accessible name");
  await page.keyboard.press("Shift+Tab");
  assert.ok(await page.evaluate(() => document.querySelector("#navigationPane").contains(document.activeElement)), "Focus stays inside navigation");
  await page.keyboard.press("Escape");
  assert.ok(await page.evaluate(() => document.activeElement.id === "openNavigation"), "Navigation restores focus");
  await openThread(page);
  await page.keyboard.press("Escape");
  assert.ok(await page.evaluate(() => Boolean(document.activeElement.closest("#messageList"))), "Thread restores focus to its trigger");
  await page.setViewportSize({ width: 320, height: 740 });
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Narrow mobile does not overflow");
});

browserCheck("mobile history guard: back closes the panel or dialog and never leaves the archive", async (page) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await ready(page);
  const start = page.url();
  await page.locator("#openNavigation").click();
  await visible(page, "#navigationPane.is-open");
  await page.goBack();
  await page.waitForFunction(() => !document.querySelector("#navigationPane").classList.contains("is-open"));
  assert.equal(await page.locator("#archiveView").isVisible(), true, "Archive stays visible after the back gesture closes the panel");
  assert.equal(page.url(), start, "The URL is unchanged by the panel close");
  // At the root, back re-arms the guard and keeps the archive on this page.
  await page.goBack();
  await settle(page);
  assert.equal(await page.locator("#archiveView").isVisible(), true, "Root back keeps the archive");
  assert.ok(page.url().startsWith(origin), "Still on the same origin");
  // Closing with the button removes its own entry, so the next back is not swallowed.
  await page.locator("#openNavigation").click();
  await visible(page, "#navigationPane.is-open");
  await page.locator("#closeNavigation").click();
  await page.waitForFunction(() => !document.querySelector("#navigationPane").classList.contains("is-open") && history.state?.["slacklogger-view"] === "root");
  // The account dialog gets an entry of its own on mobile.
  await page.locator("#sessionToggle").click();
  await page.waitForFunction(() => document.getElementById("sessionDialog").open);
  await page.goBack();
  await page.waitForFunction(() => !document.getElementById("sessionDialog").open);
  assert.equal(await page.locator("#archiveView").isVisible(), true, "Archive stays visible after the dialog closes");
  assert.ok(page.url().startsWith(origin), "Still on the same origin after the dialog");
});

browserCheck("malicious API text stays inert under strict CSP", async (page) => {
  mock.hostile = true;
  await ready(page);
  await openRecent(page, M.hostile.id);
  const card = page.locator(`#messageList [data-message-id="${M.hostile.id}"]`);
  assert.ok((await card.textContent()).includes(HOSTILE), "Hostile text remains inspectable literal text");
  assert.equal(await card.locator("img:not(.message-avatar-image), script, iframe, object, [onerror]").count(), 0, "Text cannot create active nodes");
  assert.equal(await card.locator(".message-text img, .message-author img").count(), 0, "Only the controlled avatar may be an image");
  assert.equal(await page.evaluate(() => window.__executed), false);
});

browserCheck("same-origin retained avatars load without broken-image flash and fall back without retry", async (page) => {
  mock.profile = "a";
  mock.timelineItems = [parentMessage()];
  const held = hold("avatar");
  await page.goto(origin);
  await visible(page, "#recentBoundary"); await page.locator("#recentResults").click();
  await arrived(held);
  const selector = `#messageList [data-message-id="${M.a.id}"] .message-avatar-image`;
  const image = page.locator(selector);
  assert.equal(await image.evaluate((node) => getComputedStyle(node).opacity), "0", "Pending image is invisible over initials");
  assert.equal(await image.getAttribute("loading"), "lazy");
  assert.equal(await image.getAttribute("alt"), "", "Avatar does not repeat the adjacent author name");
  assert.equal(await image.getAttribute("src"), `/api/v1/workspaces/${W.a}/messages/${M.a.id}/avatar`);
  held.release();
  await page.waitForFunction((selector) => {
    const image = document.querySelector(selector);
    return image?.naturalWidth > 0 && getComputedStyle(image).opacity === "1";
  }, selector);
  assert.equal(await image.evaluate((node) => getComputedStyle(node).objectFit), "cover");
  mock.corruptAvatar = M.reply.id;
  await openThread(page);
  await page.waitForFunction((id) => !document.querySelector(`#threadView [data-message-id="${id}"] img`), M.reply.id);
  assert.equal(await page.locator(`#threadView [data-message-id="${M.reply.id}"] .message-avatar`).textContent(), "Sy", "Undecodable image leaves initials");
  assert.equal(await page.locator(`#threadView [data-message-id="${M.a.id}"] img`).getAttribute("loading"), "eager");
  mock.timelineItems = [parentMessage(), M.old];
  await page.locator("#refreshResults").click();
  await waitMessage(page, M.old.id);
  await page.waitForFunction((id) => !document.querySelector(`#messageList [data-message-id="${id}"] img`), M.old.id);
  assert.equal(await page.locator(`#messageList [data-message-id="${M.old.id}"] .message-avatar`).textContent(), "Sy", "404 leaves initials");
  await settle(page);
  for (const id of [M.old.id, M.reply.id]) assert.equal(mock.requests.filter((request) => request.path.endsWith(`/messages/${id}/avatar`)).length, 1, "Failed avatar is not retried");
});

browserCheck("avatar paths reject malformed identifiers and ignore response-supplied image URLs", async (page) => {
  const externalAuthor = { ...M.a.author, avatar_url: "https://external.invalid/track", image_72: "//external.invalid/track" };
  const invalid = [
    { ...M.old, id: "../outside" },
    { ...M.old, id: `${M.old.id}?redirect=https://external.invalid` },
    { ...M.old, id: uuid(901), workspace_id: "//external.invalid" },
    { ...M.old, id: uuid(902), workspace_id: W.b },
    { ...M.old, id: "AAAAAAAA-0000-4000-8000-000000000001" },
  ];
  mock.timelineItems = [{ ...M.a, author: externalAuthor }, ...invalid];
  await ready(page);
  assert.equal(await page.locator("#messageList .message-card").count(), 6);
  assert.equal(await page.locator("#messageList .message-avatar-image").count(), 1, "Only canonical message and selected-workspace UUIDs get images");
  const image = page.locator("#messageList .message-avatar-image");
  assert.equal(await image.getAttribute("src"), `/api/v1/workspaces/${W.a}/messages/${M.a.id}/avatar`);
});

browserCheck("late avatar completion cannot restore images after logout", async (page) => {
  mock.profile = "a";
  mock.timelineItems = [parentMessage()];
  const held = hold("avatar");
  await page.goto(origin);
  await visible(page, "#recentBoundary"); await page.locator("#recentResults").click();
  await arrived(held);
  await page.locator("#sessionToggle").click();
  await page.locator("#clearToken").click();
  await welcome(page);
  await noPrivateDOM(page);
  held.release();
  await page.waitForFunction(() => !document.querySelector("#loginButton").disabled);
  await settle(page);
  await noPrivateDOM(page);
});

browserCheck("search is private POST and uses no bearer or browser persistence", async (page) => {
  await ready(page);
  await page.locator("#searchOpen").click();
  await page.locator("#searchQuery").fill("synthetic search words");
  await page.locator("#searchForm button[type=submit]").click();
  await page.waitForFunction(() => document.querySelector("#messageList").getAttribute("aria-busy") === "false");
  assert.ok(mock.requests.some((request) => request.path.endsWith("/search") && request.method === "POST" && !request.hasQuery), "Search goes in POST body only");
  assert.equal(new URL(page.url()).search, "", "Search never enters location");
  assert.equal(await page.locator('input[type="password"], input[type="file"]').count(), 0);
});

browserCheck("default view shows only history before the 3-month boundary until recent is opened", async (page) => {
  mock.profile = "a";
  await page.goto(origin);
  await visible(page, "#recentBoundary");
  await visible(page, `#messageList [data-message-id="${M.old.id}"]`);
  assert.equal(await page.locator("#messageList .message-card").count(), 1, "Only the older-window message is loaded");
  assert.equal(await page.locator(`#messageList [data-message-id="${M.a.id}"]`).count(), 0, "Recent messages stay hidden");
  assert.equal(await page.locator("#resultsMeta").textContent(), "1 件を表示中（3か月より前のメッセージ・古い順、新しいものは下）");
  assert.match(await page.locator("#recentBoundary").textContent(), /^3か月前の境目（.+）より前のメッセージを表示しています。$/);
  assert.equal(await page.locator("#recentResults").textContent(), "最近3か月のメッセージを表示");
  assert.equal(await page.locator("#recentResults").isVisible(), true);
  await settle(page);
  assert.equal(await page.evaluate(() => window.__refreshPending()), 0, "No 60-second refresh before recent is shown");
  assert.equal(await page.locator("#liveUpdateStatus").textContent(), "", "The update note is absent while updates are off");
  await shot(page, "older-window-desktop");
  await page.locator("#recentResults").click();
  await waitMessage(page, M.a.id);
  assert.equal(await page.locator("#resultsMeta").textContent(), "2 件を表示中（古い順、新しいものは下）· 保存済みメッセージを60秒ごとに更新");
  assert.match(await page.locator("#recentBoundary").textContent(), /以降のメッセージまで表示しています。$/);
  assert.equal(await page.locator("#recentResults").isHidden(), true, "The button is removed after the last recent page");
  assert.equal(await page.locator("#messageList .message-card").last().getAttribute("data-message-id"), M.a.id, "Recent messages are appended at the bottom");
  assert.ok(await page.evaluate(() => window.__refreshPending() > 0), "60-second refresh starts after recent is shown");
  assert.deepEqual(mock.requests.filter((request) => request.timelineWindow).map((request) => request.timelineWindow), ["older", "recent-exact"]);
  // Reloading returns the channel to the closed state and stops the refresh until recent is opened again.
  await page.locator("#refreshResults").click();
  await page.waitForFunction(() => document.querySelector("#recentResults").textContent === "最近3か月のメッセージを表示" && !document.querySelector("#recentResults").disabled);
  assert.equal(await page.locator(`#messageList [data-message-id="${M.a.id}"]`).count(), 0, "Reload closes the recent window");
  assert.equal(await page.evaluate(() => window.__refreshPending()), 0, "Reload does not keep the refresh timer");
});

browserCheck("recent window loads in pages, appends at the bottom and removes the button after the last page", async (page) => {
  mock.profile = "a";
  mock.newest = true;
  mock.hostile = true;
  mock.pageSize = 1;
  await page.goto(origin);
  await visible(page, "#recentBoundary");
  await page.locator("#recentResults").click();
  await waitMessage(page, M.a.id);
  assert.equal(await page.locator("#recentResults").textContent(), "さらに新しいメッセージを読み込む");
  assert.equal(await page.locator("#messageList .message-card").count(), 2, "Older item and the first recent page only");
  await page.locator("#recentResults").click();
  await waitMessage(page, M.newest.id);
  assert.equal(await page.locator("#recentResults").textContent(), "さらに新しいメッセージを読み込む");
  await page.locator("#recentResults").click();
  await waitMessage(page, M.hostile.id);
  await page.waitForFunction(() => document.querySelector("#recentResults").hidden);
  const ids = await page.locator("#messageList .message-card").evaluateAll((cards) => cards.map((card) => card.dataset.messageId));
  assert.deepEqual(ids, [M.old.id, M.a.id, M.newest.id, M.hostile.id], "Chronological order with no duplicates");
  assert.equal(await page.locator("#resultsMeta").textContent(), "4 件を表示中（古い順、新しいものは下）· 保存済みメッセージを60秒ごとに更新");
  assert.ok(await page.evaluate(() => window.__refreshPending() > 0), "Refresh is enabled once recent has been shown");
  assert.equal(await page.locator("#messageList .message-card").evaluateAll((cards) => cards.length), 4);
});

browserCheck("empty older history shows the boundary empty state and the recent button", async (page) => {
  mock.profile = "b";
  await page.goto(origin);
  await visible(page, "#recentBoundary");
  await page.waitForFunction(() => document.querySelector("#messageList").textContent.includes("3か月より前のメッセージはありません。"));
  assert.equal(await page.locator("#resultsMeta").textContent(), "3か月より前のメッセージはありません。最近3か月のメッセージは下のボタンで表示できます。");
  assert.equal(await page.locator("#recentResults").textContent(), "最近3か月のメッセージを表示");
  await page.locator("#recentResults").click();
  await waitMessage(page, M.b.id);
  assert.equal(await page.locator("#resultsMeta").textContent(), "1 件を表示中（古い順、新しいものは下）· 保存済みメッセージを60秒ごとに更新");
});

browserCheck("recent window layout fits desktop and mobile widths", async (page) => {
  await page.setViewportSize({ width: 390, height: 844 });
  mock.profile = "a";
  await page.goto(origin);
  await visible(page, "#recentBoundary");
  await shot(page, "older-window-mobile");
  await page.locator("#recentResults").click();
  await waitMessage(page, M.a.id);
  await settle(page);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Mobile does not overflow");
  assert.ok(await page.locator("#recentControls").isVisible(), "Boundary footer stays visible at mobile width");
  await shot(page, "recent-window-mobile");
  await page.setViewportSize({ width: 1440, height: 1000 });
  await settle(page);
  await shot(page, "recent-window-desktop");
});

const FILE_IDS = { image: uuid(301), document: uuid(302), broken: uuid(303), failed: uuid(304), pending: uuid(305) };
const DOCUMENT_BYTES = Buffer.from("synthetic attachment body");
const ATTACHMENTS = {
  [FILE_IDS.image]: { type: "image/gif", disposition: "inline; filename=\"synthetic.gif\"", body: AVATAR_GIF },
  [FILE_IDS.document]: { type: "application/octet-stream", disposition: "attachment; filename=\"__.txt\"; filename*=UTF-8''%E5%90%88%E6%88%90.txt", body: DOCUMENT_BYTES },
  [FILE_IDS.broken]: { status: 503 },
};
const WITH_FILES = message(109, "a", "Synthetic attachment record", "1790816950.000001", { files: [
  { id: FILE_IDS.image, name: "synthetic.gif", mime_type: "image/gif", size: AVATAR_GIF.length, state: "ready", delivery: "inline" },
  { id: FILE_IDS.document, name: HOSTILE, mime_type: "text/plain", size: 1536, state: "ready", delivery: "download" },
  { id: FILE_IDS.broken, name: "broken.png", mime_type: "image/png", size: 1073741824, state: "ready", delivery: "inline" },
  { id: FILE_IDS.failed, name: "failed.bin", mime_type: null, size: null, state: "failed", delivery: "none", unavailable_reason: "too_large" },
  { id: FILE_IDS.pending, name: "pending.bin", mime_type: null, size: 0, state: "pending", delivery: "none" },
  { id: "../../me", name: "invalid.bin", mime_type: null, size: 1, state: "ready", delivery: "download" },
] });
const contentReads = () => mock.requests.filter((request) => request.path.endsWith("/content"));

browserCheck("attachments are requested only when asked and show why content is missing", async (page) => {
  mock.timelineItems = [WITH_FILES];
  mock.profile = "a";
  await page.goto(origin);
  await openRecent(page, WITH_FILES.id);
  const rows = page.locator(`#messageList [data-message-id="${WITH_FILES.id}"] .attachment-row`);
  assert.equal(await rows.count(), 6);
  await settle(page);
  assert.equal(contentReads().length, 0, "Rendering requests no attachment content");
  assert.deepEqual(await rows.locator(".attachment-name > .attachment-meta").allTextContents(), [
    `${AVATAR_GIF.length} B · image/gif`, "1.5 KB · text/plain", "1 GB · image/png",
    "サイズ不明 · 種類不明", "0 B · 種類不明", "1 B · 種類不明",
  ]);
  assert.match(await rows.nth(3).textContent(), /Slack から取得できませんでした/);
  assert.match(await rows.nth(4).textContent(), /まだ保存していません/);
  assert.match(await rows.nth(5).textContent(), /ダウンロードできません/);
  for (const index of [3, 4, 5]) assert.equal(await rows.nth(index).locator("a, button, img").count(), 0);
  assert.equal(await rows.nth(1).locator("img").count(), 0, "A hostile name stays text");
  assert.deepEqual(await rows.nth(1).getByRole("button").allTextContents(), ["プレビュー"], "Downloads have no image button");

  await rows.nth(0).getByRole("button", { name: "画像を表示: synthetic.gif" }).click();
  await page.waitForFunction(() => document.querySelector("img.attachment-image")?.naturalWidth === 1);
  assert.deepEqual(await rows.nth(0).locator("img").evaluate((image) => [image.clientWidth, image.clientHeight]), [1, 1], "A small image is not enlarged");
  await rows.nth(0).getByRole("button").waitFor({ state: "hidden" });
  assert.deepEqual(contentReads().map((request) => request.path), [`/api/v1/workspaces/${W.a}/files/${FILE_IDS.image}/content`]);
  assert.equal(contentReads()[0].fetchSite, "same-origin");

  const retry = rows.nth(2).getByRole("button", { name: "画像を表示: broken.png" });
  await retry.click();
  await rows.nth(2).locator(".attachment-error").waitFor();
  await page.waitForFunction(() => !document.querySelector(".attachment-error").closest("li").querySelector("button").disabled);
  assert.equal(await rows.nth(2).locator("img").count(), 0);
  await retry.click();
  await rows.nth(2).locator(".attachment-error").waitFor();
  assert.equal(await rows.nth(2).locator(".attachment-error").count(), 1, "One failure note");
  assert.equal(contentReads().length, 3);

  const [download] = await Promise.all([page.waitForEvent("download"), rows.nth(1).getByRole("link").click()]);
  assert.equal(download.suggestedFilename(), "合成.txt");
  const saved = path.join(ARTIFACTS, "synthetic-download");
  await download.saveAs(saved);
  assert.deepEqual(await fs.readFile(saved), DOCUMENT_BYTES);
  await fs.rm(saved);
  await shot(page, "attachments-desktop");

  await page.locator("#filesTab").click();
  const listed = page.locator("#messageList .files-card .attachment-row");
  assert.equal(await listed.count(), 6);
  assert.equal(await listed.getByRole("link").count(), 3);
  await page.setViewportSize({ width: 390, height: 844 });
  await settle(page);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Mobile does not overflow");
  await shot(page, "attachments-mobile");
});

const attached = (n, name) => ({ id: uuid(n), name, mime_type: "application/pdf", size: 2048, state: "ready", delivery: "download" });

browserCheck("the file list shows who sent each file and when, and opens that message", async (page) => {
  const target = message(401, "a", "Synthetic message with a file :smile:", "1790816400.500000", { files: [attached(421, "synthetic-plan.pdf")] });
  // Enough later messages that the target is out of view until the list is moved to it.
  const later = Array.from({ length: 30 }, (_, index) => message(430 + index, "a", `Synthetic later record ${index}`, `${1790816500 + index}.000001`));
  mock.timelineItems = [M.old, target, ...later];
  mock.profile = "a";
  await page.goto(origin);
  await openRecent(page, target.id);
  await page.locator("#filesTab").click();
  const card = page.locator(`#messageList .files-card[data-message-id="${target.id}"]`);
  assert.equal(await page.locator("#messageList .files-card").count(), 1);
  assert.equal(await card.locator(".message-author").textContent(), "Synthetic author a");
  assert.match(await card.locator("time.message-time").textContent(), /^\d{4}\/\d{2}\/\d{2} \d{2}:\d{2}$/);
  assert.equal(await card.locator(".message-channel").textContent(), "#synthetic-channel-a");
  assert.ok((await card.locator(".message-text").textContent()).startsWith("Synthetic message with a file"));
  assert.equal(await card.locator(".message-avatar").count(), 1);
  assert.ok(!(await card.locator(".message-heading").textContent()).includes("·"));
  // A quiet refresh keeps the card, so that the focus on its button stays.
  const open = card.getByRole("button", { name: "メッセージを開く" });
  await open.focus();
  const reads = mock.requests.length;
  await page.evaluate(() => window.__tickRefresh());
  await page.waitForFunction(() => window.__refreshPending() > 0);
  assert.ok(mock.requests.length > reads, "Refreshed");
  assert.ok(await open.evaluate((button) => document.activeElement === button));
  await shot(page, "files-list-desktop");

  await open.click();
  assert.equal(await page.locator("#messagesTab").getAttribute("aria-selected"), "true");
  const shown = page.locator(`#messageList [data-message-id="${target.id}"]`);
  await settle(page);
  assert.ok(await shown.evaluate((node) => node.classList.contains("is-jump-target") && document.activeElement === node));
  assert.ok(await shown.evaluate((node) => {
    const list = document.querySelector("#messageList").getBoundingClientRect(), box = node.getBoundingClientRect();
    return box.top >= list.top - 1 && box.bottom <= list.bottom + 1;
  }), "The message is in view");
  assert.equal(await page.locator(".is-jump-target").count(), 1);
  await shot(page, "files-opened-message-desktop");
  // Choosing a tab again draws the list without the mark.
  await page.locator("#filesTab").click();
  await page.locator("#messagesTab").click();
  assert.equal(await page.locator(".is-jump-target").count(), 0);
});

browserCheck("the file list opens the thread of a reply", async (page) => {
  const parent = { ...M.a, files: [attached(422, "synthetic-parent.pdf")] };
  const reply = { ...M.reply, files: [attached(423, "synthetic-reply.pdf")] };
  mock.searchItems = [reply, parent];
  await ready(page);
  // The channel list holds only top-level messages; a search can return replies.
  await page.locator("#searchOpen").click();
  await page.locator("#searchQuery").fill("Synthetic");
  await page.locator("#searchQuery").press("Enter");
  await waitMessage(page, reply.id);
  await page.locator("#filesTab").click();
  const card = page.locator(`#messageList .files-card[data-message-id="${reply.id}"]`);
  assert.equal(await card.getByRole("button", { name: "メッセージを開く" }).count(), 0);
  assert.equal(await page.locator(`#messageList .files-card[data-message-id="${parent.id}"]`).getByRole("button", { name: "メッセージを開く" }).count(), 1);
  await card.getByRole("button", { name: "スレッドを開く" }).click();
  await visible(page, `#threadView [data-message-id="${M.reply.id}"]`);
  assert.ok(mock.requests.some((request) => request.path === `/api/v1/workspaces/${W.a}/messages/${reply.id}/thread`));
  assert.equal(await page.locator("#filesTab").getAttribute("aria-selected"), "true");
  assert.ok(await card.evaluate((node) => node.classList.contains("is-thread-selected")));
  assert.ok(await page.locator(`#threadView [data-message-id="${M.reply.id}"]`).evaluate((node) => node.classList.contains("is-thread-selected")));
  await shot(page, "files-opened-thread-desktop");
  await page.locator("#closeThread").click();
  await page.setViewportSize({ width: 390, height: 844 });
  await settle(page);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Mobile does not overflow");
  await shot(page, "files-list-mobile");
  await card.getByRole("button", { name: "スレッドを開く" }).click();
  await visible(page, `#threadView [data-message-id="${M.reply.id}"]`);
  assert.equal(await page.locator("#detailPane").getAttribute("aria-modal"), "true");
  await shot(page, "files-opened-thread-mobile");
});

const listedOnly = (id, reason, extra = {}) => ({ id: uuid(id), slack_file_id: `FSYN${id}`, name: null, mime_type: null, size: null, reason, ...extra });
const WITH_UNRESOLVED = message(110, "a", "Synthetic unresolved attachments", "1790816951.000001", { unresolved_files: [
  listedOnly(311, "metadata_missing", { availability: "free_plan_hidden" }),
  listedOnly(312, "hidden_by_limit"),
  listedOnly(313, "tombstoned"),
  listedOnly(314, "deleted"),
  listedOnly(315, "metadata_missing", { availability: "quarantined" }),
  listedOnly(316, "access_limited"),
  listedOnly(317, "metadata_missing", { availability: "<b>unknown</b>" }),
  listedOnly(318, "tombstoned", { name: "synthetic-named.txt" }),
] });

browserCheck("an attachment without content says why", async (page) => {
  mock.timelineItems = [WITH_UNRESOLVED];
  mock.profile = "a";
  await page.goto(origin);
  await openRecent(page, WITH_UNRESOLVED.id);
  const rows = page.locator(`#messageList [data-message-id="${WITH_UNRESOLVED.id}"] .attachment-row`);
  const expected = ["無料プランで非表示のファイル", "無料プランで非表示のファイル", "Slack で削除されたファイル", "Slack で削除されたファイル",
    "正しく取得できなかったファイル", "アクセスが制限されたファイル", "情報がないファイル", "synthetic-named.txtSlack で削除されたファイル"];
  assert.deepEqual(await rows.allTextContents(), expected);
  assert.equal(await rows.locator("a, button, img").count(), 0);
  await shot(page, "unresolved-attachments-desktop");
  await page.setViewportSize({ width: 390, height: 844 });
  await settle(page);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Mobile does not overflow");
  await shot(page, "unresolved-attachments-mobile");
});

browserCheck("reactions show under a message with who reacted on hover", async (page) => {
  const people = Array.from({ length: 3 }, (_, i) => `UREACTOR00${i + 1}`);
  const reacted = message(190, "a", "Synthetic reacted record", "1790816450.000001", { reactions: [
    { name: "+1", count: 3, users: people }, { name: "eyes", count: 1, users: [people[0]] },
    { name: "bow::skin-tone-3", count: 12, users: [people[1]] }, { name: "synthetic_custom_" + "x".repeat(80), count: 2, users: [people[2], "UREACTOR009"] },
    { name: HOSTILE, count: 1, users: [] },
  ] });
  mock.timelineItems = [reacted];
  mock.userNames = { UREACTOR001: "合成 一郎", UREACTOR002: "合成 花子", UREACTOR003: HOSTILE };
  mock.profile = "a";
  await page.goto(origin);
  await openRecent(page, reacted.id);
  const chips = page.locator(`#messageList [data-message-id="${reacted.id}"] .reaction`);
  assert.equal(await chips.count(), 5);
  assert.equal((await chips.nth(0).textContent()), "\u{1f44d}3");
  assert.equal(await chips.nth(0).getAttribute("title"), `合成 一郎、合成 花子、${HOSTILE}\n:+1:`);
  assert.equal(await chips.nth(2).getAttribute("title"), "合成 花子、ほか 11 人\n:bow::skin-tone-3:");
  assert.match(await chips.nth(3).textContent(), /^:synthetic_custom_x+:2$/);
  assert.equal(await page.locator("#messageList .reaction img").count(), 0, "Names stay text");
  await chips.nth(0).hover();
  await shot(page, "reactions-desktop");
  await page.setViewportSize({ width: 390, height: 780 });
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), true);
  await shot(page, "reactions-mobile");
});

browserCheck("custom emoji replace their names once the list arrives; a missing image keeps the name", async (page) => {
  const stored = "a1".repeat(32), absent = "b2".repeat(32);
  mock.emoji = { stored, list: { images: { "合成の絵": stored, synthetic_absent: absent }, aliases: { "合成の同意": "+1" } } };
  const decorated = message(191, "a", "本文:合成の絵:と :合成の同意: と :synthetic_unknown:", "1790816460.000001", { reactions: [
    { name: "合成の絵", count: 2, users: [] }, { name: "合成の同意", count: 1, users: [] }, { name: "synthetic_absent", count: 1, users: [] },
  ] });
  mock.timelineItems = [decorated];
  mock.profile = "a";
  const held = hold("emoji");
  await page.goto(origin);
  await openRecent(page, decorated.id);
  const card = page.locator(`#messageList [data-message-id="${decorated.id}"]`);
  assert.equal(await card.locator("img.custom-emoji").count(), 0);
  assert.match(await card.locator(".message-text").textContent(), /本文:合成の絵:と :合成の同意:/);
  await arrived(held);
  held.release();
  await page.waitForFunction(() => [...document.querySelectorAll("#messageList img.custom-emoji")].filter((image) => image.naturalWidth === 1).length === 2);
  // The image that does not exist turns back into its name.
  await page.waitForFunction(() => document.querySelectorAll("#messageList img.custom-emoji").length === 2);
  assert.equal(await card.locator(".message-text").textContent(), "本文と \u{1f44d} と :synthetic_unknown:");
  const chips = card.locator(".reaction");
  assert.equal(await chips.nth(0).locator("img.custom-emoji").getAttribute("alt"), ":合成の絵:");
  assert.equal(await chips.nth(1).textContent(), "\u{1f44d}1");
  assert.equal(await chips.nth(2).textContent(), ":synthetic_absent:1");
  const reads = mock.requests.filter((request) => request.path.includes("/emoji/"));
  assert.ok(reads.length >= 2 && reads.every((request) => request.fetchSite === "same-origin"));
  const size = await chips.nth(0).locator("img").boundingBox();
  assert.deepEqual([size.width, size.height], [18, 18]);
  await shot(page, "custom-emoji-desktop");
  await page.setViewportSize({ width: 390, height: 780 });
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), true);
  await shot(page, "custom-emoji-mobile");
});

// Attachment previews. Every file below is synthetic.
function syntheticPdf(text) {
  const stream = `BT /F1 36 Tf 60 700 Td (${text}) Tj ET`;
  const objects = ["<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
    `<< /Length ${stream.length} >>\nstream\n${stream}\nendstream`, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"];
  let out = "%PDF-1.4\n";
  const at = objects.map((object, index) => { const offset = out.length; out += `${index + 1} 0 obj\n${object}\nendobj\n`; return offset; });
  const table = out.length;
  out += `xref\n0 6\n0000000000 65535 f \n${at.map((offset) => `${String(offset).padStart(10, "0")} 00000 n \n`).join("")}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n${table}\n%%EOF\n`;
  return Buffer.from(out);
}
const PREVIEW_MARKDOWN = `# 合成の見出し

本文の**太字**と\`コード\`と~~取り消し~~。
次の行 snake_case_name

## 箇条書き
- 項目 1
  - 入れ子の項目
- [x] 済みの項目
1. 番号 1
2. 番号 2

> 引用の行

| 列 A | 列 B |
| --- | :-: |
| 値 1 | <b>値 2</b> |

\`\`\`
<script>window.__executed = true</script>
\`\`\`

<script>window.__executed = true</script>
<img src="https://external.invalid/raw.png" onerror="window.__executed=true">
<iframe src="https://external.invalid/frame"></iframe>
![外部の画像](https://external.invalid/image.png)
[安全なリンク](https://external.invalid/page) <https://external.invalid/bare>
[スクリプト](javascript:window.__executed=true) [データ](data:text/html,x) [相対](/auth/slack/logout) [認証情報](https://user:pass@external.invalid/)
---
`;
// "名前,値\n合成,1\n" in Shift_JIS.
const SJIS_CSV = Buffer.from([0x96, 0xbc, 0x91, 0x4f, 0x2c, 0x92, 0x6c, 0x0a, 0x8d, 0x87, 0x90, 0xac, 0x2c, 0x31, 0x0a]);
const TEXT_LIMIT = 1024 * 1024, PDF_LIMIT = 20 * 1024 * 1024;
const PREVIEWS = [
  ["pdf", "synthetic.pdf", "application/pdf", syntheticPdf("SYNTHETIC PDF")],
  ["markdown", "synthetic.md", "text/plain", Buffer.from(PREVIEW_MARKDOWN)],
  ["text", "synthetic.txt", "text/plain", Buffer.from("﻿合成の本文\n  <b>タグは文字のまま</b>\n")],
  ["csv", "synthetic.csv", "application/vnd.ms-excel", SJIS_CSV],
  ["broken", "broken.txt", "text/plain", Buffer.from([0x41, 0xff, 0xfe, 0xfd, 0x80, 0xff])],
  ["binary", "binary.log", "text/plain", Buffer.from([0x41, 0x00, 0x42])],
  ["fake", "fake.pdf", "application/pdf", Buffer.from("<script>window.__executed = true</script>")],
  ["grown", "grown.txt", "text/plain", Buffer.alloc(TEXT_LIMIT + 1, 0x61), 10],
  ["gone", "gone.md", "text/markdown", null],
].map(([key, name, mime, body, size], index) => ({ key, id: uuid(401 + index), name, mime, body, size: size ?? body?.length ?? 10 }));
for (const file of PREVIEWS) ATTACHMENTS[file.id] = file.body ? { type: "application/octet-stream", disposition: "attachment", body: file.body } : { status: 503 };
// Rows that get only a download: over the limit, unknown size, Office files and other types.
const NOT_PREVIEWED = [["large.pdf", "application/pdf", PDF_LIMIT + 1], ["large.md", "text/markdown", TEXT_LIMIT + 1], ["nosize.txt", "text/plain", null],
  ["sheet.xlsx", "text/plain", 10], ["slides.pptx", "application/pdf", 10], ["letter.docx", "text/plain", 10], ["page.svg", "image/svg+xml", 10], ["archive.zip", "application/zip", 10]]
  .map(([name, mime, size], index) => ({ id: uuid(451 + index), name, mime, size }));
const AT_LIMIT = [["edge.pdf", "application/pdf", PDF_LIMIT], ["edge.csv", "text/csv", TEXT_LIMIT]].map(([name, mime, size], index) => ({ id: uuid(471 + index), name, mime, size }));
const asFile = (file) => ({ id: file.id, name: file.name, mime_type: file.mime, size: file.size, state: "ready", delivery: "download" });
const WITH_PREVIEWS = message(111, "a", "Synthetic preview record", "1790816952.000001", { files: [...PREVIEWS, ...NOT_PREVIEWED, ...AT_LIMIT].map(asFile) });
const previewButton = (page, key) => page.locator("#messageList").getByRole("button", { name: `プレビュー: ${PREVIEWS.find((file) => file.key === key).name}` });
async function openPreviews(page) {
  mock.timelineItems = [WITH_PREVIEWS]; mock.profile = "a";
  await page.goto(origin);
  await openRecent(page, WITH_PREVIEWS.id);
}
async function showPreview(page, key) { await previewButton(page, key).click(); await visible(page, "#previewDialog[open]"); }
async function previewMessage(page, expected) {
  await page.waitForFunction((text) => document.querySelector("#previewStatus").textContent === text, expected);
  assert.equal(await page.locator("#previewBody > *").count(), 0);
}
async function previewClosed(page) {
  await page.waitForFunction(() => !document.querySelector("#previewDialog").open);
  assert.equal(await page.locator("#previewBody > *").count(), 0, "Closing removes the content");
  assert.equal(await page.locator("#previewName").textContent(), "");
}

browserCheck("previews are offered only for supported files within the limits", async (page) => {
  await openPreviews(page);
  const names = await page.locator("#messageList .attachment-preview-open").evaluateAll((buttons) => buttons.map((button) => button.getAttribute("aria-label").replace("プレビュー: ", "")));
  assert.deepEqual(names, [...PREVIEWS, ...AT_LIMIT].map((file) => file.name));
  const rows = page.locator(`#messageList [data-message-id="${WITH_PREVIEWS.id}"] .attachment-row`);
  assert.equal(await rows.getByRole("link").count(), WITH_PREVIEWS.files.length, "Every stored file keeps its download");
  await settle(page);
  assert.equal(contentReads().length, 0, "Rendering requests no attachment content");
});

browserCheck("markdown preview formats headings and lists and keeps hostile content inert", async (page) => {
  await openPreviews(page);
  await showPreview(page, "markdown");
  const body = page.locator("#previewBody .markdown-body");
  await body.waitFor();
  assert.equal(await page.locator("#previewName").textContent(), "synthetic.md");
  assert.equal(await body.locator(".markdown-level-1").textContent(), "合成の見出し");
  assert.equal(await body.locator(".markdown-level-2").textContent(), "箇条書き");
  assert.deepEqual(await body.locator(":scope > ul > li").evaluateAll((items) => items.map((item) => item.firstChild.textContent)), ["項目 1", "☑ 済みの項目"]);
  assert.deepEqual(await body.locator("ul ul > li").allTextContents(), ["入れ子の項目"]);
  assert.deepEqual(await body.locator("ol > li").allTextContents(), ["番号 1", "番号 2"]);
  assert.equal(await body.locator("strong").textContent(), "太字");
  assert.equal(await body.locator("s").textContent(), "取り消し");
  assert.equal(await body.locator("em").count(), 0, "Underscores inside names stay");
  assert.equal(await body.locator("blockquote").textContent(), "引用の行");
  assert.deepEqual(await body.locator("th, td").allTextContents(), ["列 A", "列 B", "値 1", "<b>値 2</b>"]);
  assert.equal(await body.locator("pre code").textContent(), "<script>window.__executed = true</script>");
  assert.equal(await body.locator("hr").count(), 1);
  assert.equal(await body.locator("script, img, iframe, object, embed, b, style, link, form").count(), 0, "HTML stays text");
  assert.match(await body.textContent(), /<img src="https:\/\/external\.invalid\/raw\.png"/);
  assert.equal(await body.locator(".markdown-image").textContent(), "［画像: 外部の画像］");
  assert.deepEqual(await body.locator("a").evaluateAll((links) => links.map((link) => [link.getAttribute("href"), link.target, link.rel, link.referrerPolicy])),
    ["page", "bare"].map((tail) => [`https://external.invalid/${tail}`, "_blank", "noopener noreferrer", "no-referrer"]));
  assert.match(await body.textContent(), /\[スクリプト\]\(javascript:/);
  assert.equal(await page.evaluate(() => window.__executed), false);
  await shot(page, "preview-markdown-desktop");
  await page.setViewportSize({ width: 390, height: 844 });
  await settle(page);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth && document.querySelector("#previewDialog").getBoundingClientRect().right <= innerWidth), "Mobile does not overflow");
  await shot(page, "preview-markdown-mobile");
  await page.getByRole("button", { name: "閉じる", exact: true }).click();
  await previewClosed(page);
});

browserCheck("text and CSV previews decode UTF-8 then Shift_JIS and explain failures", async (page) => {
  await openPreviews(page);
  await showPreview(page, "text");
  await page.locator("#previewBody pre").waitFor();
  assert.equal(await page.locator("#previewBody pre").textContent(), "合成の本文\n  <b>タグは文字のまま</b>\n");
  assert.equal(await page.locator("#previewBody b").count(), 0);
  assert.equal(contentReads()[0].fetchSite, "same-origin");
  await page.keyboard.press("Escape");
  await previewClosed(page);
  await showPreview(page, "csv");
  await page.locator("#previewBody pre.is-table").waitFor();
  assert.equal(await page.locator("#previewBody pre").textContent(), "名前,値\n合成,1\n");
  await shot(page, "preview-csv-desktop");
  await page.locator("#previewClose").click();
  for (const [key, expected] of [["broken", "テキストとして読み取れないため、表示できません。"], ["binary", "テキストとして読み取れないため、表示できません。"],
    ["fake", "PDFとして表示できません。"], ["grown", "大きいため、プレビューできません。"], ["gone", "現在利用できません。時間をおいて再試行してください。"]]) {
    await showPreview(page, key);
    await previewMessage(page, expected);
    await page.locator("#previewClose").click();
    await previewClosed(page);
  }
  assert.equal(page.context().pages().length, 1, "A file that is not a PDF opens no tab");
});

browserCheck("PDF preview opens the browser's viewer in a new tab", async (page) => {
  await openPreviews(page);
  const [tab] = await Promise.all([page.context().waitForEvent("page"), previewButton(page, "pdf").click()]);
  await previewClosed(page);
  // The Linux WebKit build has no PDF viewer, so only the new tab is checked there.
  if (ENGINE === "chromium") {
    await tab.waitForURL(/^blob:/);
    assert.equal(await tab.evaluate(() => window.opener), null);
    assert.equal(await tab.evaluate(() => document.contentType), "application/pdf");
    await new Promise((resolve) => setTimeout(resolve, 1500));
    await tab.screenshot({ path: path.join(ARTIFACTS, "preview-pdf-tab.png") });
  }
  await tab.close();
});

browserCheck("a refused PDF tab leaves a link, and logout releases the PDF", async (page) => {
  await openPreviews(page);
  await page.evaluate(() => {
    window.open = () => null;
    window.__revoked = [];
    const revoke = URL.revokeObjectURL.bind(URL);
    URL.revokeObjectURL = (url) => { window.__revoked.push(url); revoke(url); };
  });
  await showPreview(page, "pdf");
  const link = page.getByRole("link", { name: "PDFを開く" });
  await link.waitFor();
  const href = await link.getAttribute("href");
  assert.match(href, /^blob:/);
  assert.deepEqual([await link.getAttribute("target"), await link.getAttribute("rel")], ["_blank", "noopener"]);
  await shot(page, "preview-pdf-link-desktop");
  if (ENGINE === "chromium") {
    const [tab] = await Promise.all([page.context().waitForEvent("page"), link.click()]);
    await tab.waitForURL(/^blob:/);
    assert.equal(await tab.evaluate(() => document.contentType), "application/pdf");
    await tab.close();
  }
  await page.locator("#previewClose").click();
  await previewClosed(page);
  assert.deepEqual(await page.evaluate(() => window.__revoked), [], "A tab can still load the PDF after the dialog closes");
  await page.locator("#sessionToggle").click();
  await page.locator("#clearToken").click();
  await welcome(page);
  assert.deepEqual(await page.evaluate(() => window.__revoked), [href]);
});

browserCheck("hiding the page or leaving the session closes a preview and drops late content", async (page) => {
  await openPreviews(page);
  await showPreview(page, "text");
  await page.locator("#previewBody pre").waitFor();
  await visibility(page, "hidden");
  await previewClosed(page);
  await visibility(page, "visible");
  await openRecent(page, WITH_PREVIEWS.id);
  const held = hold("content");
  await showPreview(page, "markdown"); await arrived(held);
  await page.locator("#previewClose").click();
  await previewClosed(page);
  await showPreview(page, "text");
  await page.locator("#previewBody pre").waitFor();
  held.release(); await settle(page);
  assert.equal(await page.locator("#previewName").textContent(), "synthetic.txt", "A closed preview never replaces the next one");
  assert.equal(await page.locator("#previewBody .markdown-body").count(), 0);
  await page.locator("#previewClose").click();
  const original = ATTACHMENTS[PREVIEWS[1].id];
  ATTACHMENTS[PREVIEWS[1].id] = { status: 401 };
  try {
    await previewButton(page, "markdown").click();
    await welcome(page);
    await previewClosed(page);
    await noPrivateDOM(page);
  } finally { ATTACHMENTS[PREVIEWS[1].id] = original; }
});

browserCheck("back on a phone closes the preview and stays in the archive", async (page) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await openPreviews(page);
  await showPreview(page, "text");
  await page.locator("#previewBody pre").waitFor();
  await page.evaluate(() => history.back());
  await previewClosed(page);
  await visible(page, "#archiveView");
  await page.waitForFunction(() => history.state?.["slacklogger-view"] === "root");
});

browserCheck("long hostile markdown renders quickly", async (page) => {
  await openPreviews(page);
  const elapsed = await page.evaluate((limit) => {
    const inputs = ["[", "](", "[a](", "[a](b ", "*", "**a", "`", "~~a", "<http://", "![", "- ", "> ", "|", "| a |\n|---|\n", "- - - ", "# ", "\\", " ", "\t- a\n  "]
      .map((part) => part.repeat(Math.floor(limit / part.length)));
    inputs.push(Array.from({ length: 2000 }, (_, depth) => `${" ".repeat(depth % 400)}${depth % 2 ? "-" : "1."} item`).join("\n"), `${"> ".repeat(2000)}deep`, `- a${" ".repeat(limit)}x`);
    let slowest = 0;
    for (const input of inputs) { const start = performance.now(); renderMarkdown(input.slice(0, limit)); slowest = Math.max(slowest, performance.now() - start); }
    return Math.round(slowest);
  }, 128 * 1024);
  console.log(`# slowest hostile markdown (128 KiB): ${elapsed} ms`);
  assert.ok(elapsed < 5000, `Slowest ${elapsed} ms`);
});

const iconReads = () => mock.requests.filter((request) => request.path.endsWith("/icon"));
const rail = (page) => page.locator("#workspaceRail");
const tabIcon = (page) => page.locator('link[rel="icon"]').evaluateAll((links) => links.map((link) => [link.getAttribute("href"), link.getAttribute("type")]));
const APP_TAB_ICON = [["/favicon.svg", "image/svg+xml"]];

browserCheck("the workspace icon replaces the letter once it has loaded", async (page) => {
  mock.icon = "ok";
  const held = hold("icon");
  await ready(page); await arrived(held);
  assert.equal(await rail(page).textContent(), "S", "The letter shows while the icon loads");
  assert.deepEqual(await tabIcon(page), APP_TAB_ICON, "The tab keeps the app icon while the image loads");
  assert.equal(await rail(page).evaluate((element) => element.classList.contains("has-icon")), false);
  held.release();
  await page.waitForFunction(() => document.querySelector("#workspaceRail.has-icon img.is-loaded")?.naturalWidth === 1);
  const box = await page.evaluate(() => ["#workspaceRail", "#workspaceRail img"].map((selector) => { const r = document.querySelector(selector).getBoundingClientRect(); return [r.width, r.height]; }));
  assert.deepEqual(box[0], [38, 38]); assert.deepEqual(box[1], [38, 38]);
  assert.deepEqual(await tabIcon(page), [[`/api/v1/workspaces/${W.a}/icon`, null]], "The tab shows the workspace icon");
  assert.equal(await rail(page).getAttribute("aria-label"), "ワークスペース・チャンネルを開く");
  assert.deepEqual([iconReads()[0].path, iconReads()[0].fetchSite], [`/api/v1/workspaces/${W.a}/icon`, "same-origin"]);
  await shot(page, "workspace-icon-desktop");
  await page.locator("#sessionToggle").click(); await page.locator("#clearToken").click(); await welcome(page);
  assert.equal(await rail(page).locator("img").count(), 0, "Logout removes the icon");
  assert.equal(await rail(page).textContent(), "S");
  assert.deepEqual(await tabIcon(page), APP_TAB_ICON, "Logout puts the app icon back in the tab");
});

browserCheck("a missing or corrupt workspace icon keeps the letter", async (page) => {
  for (const icon of ["missing", "corrupt"]) {
    mock.icon = icon; mock.profile = "a";
    const before = iconReads().length;
    await page.goto(origin); await openRecent(page, M.a.id);
    await page.waitForFunction(() => !document.querySelector("#workspaceRail img"));
    assert.equal(await rail(page).textContent(), "S");
    assert.equal(await rail(page).evaluate((element) => element.classList.contains("has-icon")), false);
    assert.equal(iconReads().length, before + 1, "No retry");
    assert.deepEqual(await tabIcon(page), APP_TAB_ICON, "The tab keeps the app icon");
  }
});

browserCheck("before sign-in the tab shows the app icon and nothing asks for the workspace icon", async (page) => {
  mock.icon = "ok"; mock.profile = null;
  await page.goto(origin); await welcome(page); await settle(page);
  assert.deepEqual(await tabIcon(page), APP_TAB_ICON);
  assert.equal(iconReads().length, 0);
  // The drawing renders under the static CSP.
  const drawn = await page.evaluate(() => new Promise((resolve) => {
    const image = new Image();
    image.onload = () => {
      const canvas = Object.assign(document.createElement("canvas"), { width: 64, height: 64 });
      const context = canvas.getContext("2d"); context.drawImage(image, 0, 0, 64, 64);
      resolve([image.naturalWidth > 0, [...context.getImageData(6, 32, 1, 1).data], [...context.getImageData(0, 0, 1, 1).data][3]]);
    };
    image.onerror = () => resolve(null);
    image.src = "/favicon.svg";
  }));
  assert.deepEqual(drawn, [true, [63, 16, 66, 255], 0], "App colour inside, transparent rounded corner");
});

const found = (n, text) => message(n, "a", text, `18000000${n}.000001`);
const HIGHLIGHTS = [
  found(121, "Alpha ALPHA alpha ａｌｐｈａ\n*bold alpha* and `code Alpha` <https://example.invalid/hidden|link alpha>"),
  found(122, "&lt;img src=x onerror=alert(1)&gt; :unknown_alpha: tail\nİİ alpha 😀alpha"),
  found(123, "ファイル ﾌｧｲﾙ ふぁいる\nファ\nイル\n```\nalpha in a block ファイル\n```\n&gt; quoted alp\n&gt; ha end"),
];
async function search(page, query) {
  if (await page.locator("#searchForm").isHidden()) await page.locator("#globalSearch").click();
  await page.locator("#searchQuery").fill(query);
  await page.locator("#searchQuery").press("Enter");
  await page.waitForFunction(() => /件/.test(document.querySelector("#resultsMeta").textContent));
  await settle(page);
}
const marks = (page, n) => page.locator(`#messageList [data-message-id="${uuid(n)}"] .message-text mark.search-match`).allTextContents();
const bodies = (page) => page.locator("#messageList .message-text").evaluateAll((elements) => elements.map((element) => element.textContent));

browserCheck("search results mark the matched text like the server matches it", async (page) => {
  mock.searchItems = HIGHLIGHTS;
  await ready(page);
  await search(page, "zzz-no-visible-match");
  assert.equal(await page.locator("mark").count(), 0);
  const plain = await bodies(page);
  await search(page, "aLPHa");
  assert.deepEqual(await bodies(page), plain, "Marking never changes the text");
  // Case is ignored and the original spelling is kept; full width does not match.
  assert.deepEqual(await marks(page, 121), ["Alpha", "ALPHA", "alpha", "alpha", "Alpha", "alpha"]);
  assert.deepEqual(await page.locator(`#messageList [data-message-id="${uuid(121)}"]`).locator("strong mark, code mark, .message-link mark").allTextContents(), ["alpha", "Alpha", "alpha"]);
  assert.deepEqual(await marks(page, 122), ["alpha", "alpha", "alpha"]);
  assert.deepEqual(await marks(page, 123), ["alpha"], "A match never spans two lines");
  await shot(page, "search-highlight-desktop");
  await search(page, "ファイル");
  assert.deepEqual(await marks(page, 123), ["ファイル", "ファイル"], "Half width and hiragana stay unmatched, and lines are not joined");
  await search(page, "ａｌｐｈａ");
  assert.deepEqual(await marks(page, 121), ["ａｌｐｈａ"]);
  // Markup in the query or the body stays text, and a match may cross adjacent pieces of one line.
  await search(page, "<img src=x");
  assert.deepEqual(await marks(page, 122), ["<img src=x"]);
  assert.equal(await page.locator("#messageList .message-text img, #messageList .message-text script").count(), 0);
  await search(page, "bold alpha and");
  assert.deepEqual(await marks(page, 121), ["bold alpha", " and"]);
  await search(page, "_alpha: t");
  assert.equal((await marks(page, 122)).join(""), "_alpha: t");
  await search(page, "😀AL");
  assert.deepEqual(await marks(page, 122), ["😀al"]);
  await search(page, "a");
  assert.ok((await marks(page, 121)).every((text) => text.toLowerCase() === "a"));
  assert.deepEqual(await bodies(page), plain);
  await page.setViewportSize({ width: 390, height: 844 });
  await settle(page);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Mobile does not overflow");
  await page.setViewportSize({ width: 1440, height: 1000 });
  mock.timelineItems = [found(121, "alpha in the timeline")];
  await page.locator("#backToTimeline").click();
  await openRecent(page, uuid(121));
  assert.equal(await page.locator("mark").count(), 0, "The timeline is not marked");
});

browserCheck("highlighted search results keep their reactions, which are not marked", async (page) => {
  const reactor = "UREACTOR001";
  const reacted = (count) => message(124, "a", "alpha +1 body", "1800000124.000001", { reactions: [
    { name: "+1", count, users: [reactor] }, { name: "alpha_custom", count: 1, users: [reactor] },
  ] });
  mock.userNames = { [reactor]: "alpha reactor" };
  mock.searchItems = [reacted(2)];
  await ready(page);
  const card = page.locator(`#messageList [data-message-id="${uuid(124)}"]`);
  const chips = card.locator(".reaction");
  const check = async (query, count) => {
    await search(page, query);
    assert.deepEqual(await marks(page, 124), [query]);
    assert.deepEqual(await chips.allTextContents(), [`\u{1f44d}${count}`, ":alpha_custom:1"]);
    assert.equal(await card.locator(".reaction-list mark").count(), 0, "Only the message text is searched and marked");
    assert.equal(await page.locator("mark").count(), 1);
  };
  await check("alpha", 2);
  await shot(page, "search-highlight-reactions-desktop");
  // The same query with changed reactions redraws the card with both.
  mock.searchItems = [reacted(3)];
  await check("alpha", 3);
  await check("+1", 3);
});

browserCheck("a message without a stored reply has no thread link, also after a refresh", async (page) => {
  const counted = (n, count) => message(n, "a", `Synthetic reply count ${n}`, `18000001${n}.000001`,
    { thread: { parent_missing: false, ...(count === undefined ? {} : { stored_reply_count: count }) } });
  const link = (n) => page.locator(`#messageList [data-message-id="${uuid(n)}"] [data-thread-button]`);
  const shown = async (n) => (await link(n).isVisible()) ? link(n).textContent() : null;
  const all = async () => [await shown(140), await shown(141), await shown(142)];
  mock.timelineItems = [counted(140, 0), counted(141, 2), counted(142)];
  mock.profile = "a";
  await page.goto(origin);
  await openRecent(page, uuid(140));
  assert.deepEqual(await all(), [null, "スレッドを見る（2 件）", "スレッドを見る"], "An unknown count keeps the link");
  assert.ok(!(await page.locator("#messageList").innerText()).includes("0 件）"));
  assert.equal(await page.getByRole("button", { name: /スレッドを見る/ }).count(), 2, "The hidden link is not offered to assistive technology");
  await shot(page, "thread-link-zero-desktop");
  // A refresh reuses the cards: the link appears and disappears with the count.
  await link(141).evaluate((button) => { window.__keptCard = button.closest(".message-card"); });
  mock.timelineItems = [counted(140, 1), counted(141, 0), counted(142)];
  await page.waitForFunction(() => window.__refreshPending() > 0);
  await page.evaluate(() => window.__tickRefresh());
  await link(140).waitFor({ state: "visible" });
  await link(141).waitFor({ state: "hidden" });
  assert.deepEqual(await all(), ["スレッドを見る（1 件）", null, "スレッドを見る"]);
  assert.ok(await link(141).evaluate((button) => button.closest(".message-card") === window.__keptCard), "The card was reused");
  mock.searchItems = [counted(143, 0), counted(144, 3)];
  await page.locator("#globalSearch").click();
  await page.locator("#searchQuery").fill("Synthetic");
  await page.locator("#searchQuery").press("Enter");
  await link(144).waitFor({ state: "visible" });
  assert.deepEqual([await shown(143), await shown(144)], [null, "スレッドを見る（3 件）"], "Search results follow the same rule");
});

browserCheck("mention statistics: periods, own row, one person and the unanswered list", async (page) => {
  mock.mentionViewer = true;
  await page.addInitScript(() => { Date.now = () => Date.parse("2026-11-30T03:00:00Z"); });
  await ready(page);
  await page.locator("#railMentions").click();
  const rows = page.locator('table[aria-label="人ごとのメンション"] tbody tr');
  await rows.first().waitFor();
  assert.ok(await page.locator("#messageList").isHidden(), "The message list is replaced");
  assert.equal(await page.locator("#railMentions.active").count(), 1);
  assert.equal(await page.locator("#homeView.active").count(), 0);
  assert.deepEqual(await rows.evaluateAll((all) => all.map((row) => [...row.cells].map((cell) => cell.textContent))), [
    [HOSTILE, "12", "75%", "1時間30分", "3"],
    ["Synthetic own name自分", "4", "100%", "1分未満", "0"],
    ["名前未取得", "2", "0%", "", ""],
  ]);
  assert.deepEqual(await page.locator(".mention-own").allTextContents(), ["自分"]);
  const headings = (label) => page.locator(`table[aria-label="${label}"] thead th`).allTextContents();
  assert.deepEqual(await headings("人ごとのメンション"), ["名前", "受けた数", "返信をした割合", "返信までの時間", "@channel などでメンションされた数"]);
  // The bar of each row is as long as its share of the largest count.
  const bars = (label) => page.locator(`table[aria-label="${label}"] tbody tr`).evaluateAll((all) => all.map((row) => {
    const track = row.querySelector(".mention-count-track"), fill = row.querySelector(".mention-count-fill");
    return fill ? Math.round(fill.getBoundingClientRect().width / track.getBoundingClientRect().width * 100) : 0;
  }));
  assert.deepEqual(await bars("人ごとのメンション"), [100, 33, 17]);
  // Only the total is above the table, and the screen has no separators,
  // placeholders or notes in parentheses.
  const plain = async () => {
    const text = (await page.locator("#mentionView").innerText()).replace(HOSTILE, "");
    assert.doesNotMatch(text, /返事|返信なし|·|—|（|\(|日本時間|表に含みません|ユーザーグループ|bot/);
  };
  const figures = () => page.locator(".mention-figures > div").evaluateAll((all) => all.map((item) => [...item.children].map((part) => part.textContent)));
  assert.deepEqual(await figures(), [["メンション", "18件"]]);
  assert.equal(await page.locator("#mentionBody > :not(.mention-figures):not(.mention-table-wrap)").count(), 0);
  await plain();
  assert.deepEqual(await rows.evaluateAll((all) => all.map((row) => row.classList.contains("is-me"))), [false, true, false]);
  // This week in Japan, then the other choices.
  const range = (name) => page.locator(`#mentionRange [data-range="${name}"]`);
  const pressed = () => page.locator("#mentionRange button").evaluateAll((all) => all.filter((button) => button.getAttribute("aria-pressed") === "true").map((button) => button.textContent));
  assert.deepEqual(await page.locator("#mentionRange button").allTextContents(), ["今週", "先週", "今月", "先月", "期間を指定"]);
  assert.deepEqual(await pressed(), ["今週"]);
  assert.deepEqual(mock.mentionQueries.at(-1), [null, "2026-11-29T15:00:00.000000Z", "2026-12-06T15:00:00.000000Z"]);
  assert.equal(await page.locator("#mentionStatus").textContent(), "11/30〜12/6");
  await shot(page, "mentions-overview-small-desktop");
  await range("lastMonth").click();
  await page.waitForFunction(() => document.querySelector("#mentionStatus").textContent === "10/1〜10/31");
  assert.deepEqual(await pressed(), ["先月"]);
  assert.deepEqual(mock.mentionQueries.at(-1), [null, "2026-09-30T15:00:00.000000Z", "2026-10-31T15:00:00.000000Z"]);
  const before = mock.mentionQueries.length;
  assert.ok(await page.locator("#mentionCustom").isHidden());
  await range("custom").click();
  assert.deepEqual(await pressed(), ["期間を指定"]);
  assert.ok(await page.locator("#mentionFrom").evaluate((input) => input === document.activeElement), "The first date takes the focus");
  await page.locator("#mentionForm button[type=submit]").click();
  await page.waitForFunction(() => document.querySelector("#mentionStatus").dataset.state === "error");
  assert.equal(mock.mentionQueries.length, before, "No request without both dates");
  await page.locator("#mentionFrom").fill("2026-11-01");
  await page.locator("#mentionTo").fill("2026-11-15");
  await page.locator("#mentionForm button[type=submit]").click();
  await rows.first().waitFor();
  assert.deepEqual(mock.mentionQueries.at(-1), [null, "2026-10-31T15:00:00.000000Z", "2026-11-15T15:00:00.000000Z"]);
  assert.equal(await page.locator("#mentionStatus").textContent(), "11/1〜11/15");
  await shot(page, "mentions-period-custom-desktop");
  // With both dates already there, choosing the period again shows it at once.
  await range("week").click();
  await page.waitForFunction(() => document.querySelector("#mentionStatus").textContent === "11/30〜12/6");
  assert.ok(await page.locator("#mentionCustom").isHidden());
  await range("custom").click();
  await page.waitForFunction(() => document.querySelector("#mentionStatus").textContent === "11/1〜11/15");
  // One person.
  assert.ok(await page.locator("#mentionBack").isHidden());
  await page.locator('[data-user-id="UMENTIONANN"]').click();
  const channels = page.locator('table[aria-label="チャンネルごと"] tbody tr');
  await channels.first().waitFor();
  assert.equal(mock.mentionQueries.at(-1)[0], "UMENTIONANN");
  assert.equal(await page.locator("#mentionTitle").textContent(), "Synthetic mentioned へのメンション");
  assert.equal(await page.locator("#mentionBack").textContent(), "←一覧へ戻る");
  assert.deepEqual(await figures(), [["受けた数", "3件"], ["返信をした割合", "33%"], ["返信までの時間", "10分"]]);
  // The weekly chart, and the same numbers as a table for a screen reader.
  assert.deepEqual(await page.locator("#mentionBody h2").allTextContents(), ["週ごとの推移", "チャンネルごと"]);
  assert.deepEqual(await page.locator(".mention-chart-axis span").allTextContents(), ["11/16", "11/23"]);
  assert.deepEqual(await page.locator(".mention-chart-tick").allTextContents(), ["0", "1", "2", "3"]);
  assert.deepEqual(await page.locator(".mention-chart-value").allTextContents(), ["3"]);
  assert.deepEqual(await page.locator(".mention-chart-column").evaluateAll((all) => all.map((column) => Math.round(column.querySelector(".mention-chart-bar").getBoundingClientRect().height / column.getBoundingClientRect().height * 100))), [0, 100]);
  assert.equal(await page.locator(".mention-chart").getAttribute("aria-hidden"), "true");
  await page.locator(".mention-chart-column").nth(1).hover();
  assert.equal(await page.locator(".mention-chart-readout").textContent(), "2026/11/23 の週　3 件");
  await page.locator(".mention-chart-column").nth(0).click();
  assert.equal(await page.locator(".mention-chart-readout").textContent(), "2026/11/16 の週　0 件");
  assert.equal(await page.locator(".mention-chart-column.is-active").count(), 1);
  assert.deepEqual(await headings("週ごとの推移"), ["週", "受けた数"]);
  assert.deepEqual(await page.locator('table[aria-label="週ごとの推移"] tbody tr').evaluateAll((all) => all.map((row) => [...row.cells].map((cell) => cell.textContent))),
    [["2026/11/16 の週", "0"], ["2026/11/23 の週", "3"]]);
  assert.deepEqual(await headings("チャンネルごと"), ["チャンネル", "受けた数", "返信をした割合"]);
  assert.deepEqual(await channels.evaluateAll((all) => all.map((row) => [...row.cells].map((cell) => cell.textContent))), [
    ["#synthetic-open", "2", "50%"], ["#synthetic-closed", "1", "0%"],
  ]);
  assert.deepEqual(await bars("チャンネルごと"), [100, 50]);
  // The server still sends the unanswered mentions; the screen does not list them.
  assert.equal(await page.locator("#mentionBody table").count(), 2);
  assert.equal(await page.locator("#mentionBody button").count(), 0);
  assert.ok(!(await page.locator("#mentionBody").innerText()).includes("Synthetic sender"));
  await plain();
  await shot(page, "mentions-person-small-desktop");
  await page.locator("#mentionBack").click();
  await rows.first().waitFor();
  assert.ok(await page.locator('[data-user-id="UMENTIONANN"]').evaluate((button) => button === document.activeElement), "The focus returns to the name");
  // Back to the messages that were shown before.
  await page.locator("#homeView").click();
  await waitMessage(page, M.a.id);
  assert.ok(await page.locator("#mentionView").isHidden());
  assert.equal(await page.locator("#mentionBody > *").count(), 0, "Nothing is kept after leaving");
  assert.equal(await page.locator("#homeView.active").count(), 1);
  // Choosing a channel, a tab or the search leaves the statistics too.
  for (const leave of [() => page.locator("#channelList button").first().click(), () => page.locator("#railFiles").click(), () => page.locator("#globalSearch").click()]) {
    await page.locator("#railMentions").click();
    await rows.first().waitFor();
    await leave();
    await page.locator("#mentionView").waitFor({ state: "hidden" });
  }
});

browserCheck("mention statistics: a full table, twelve weeks and a year of weeks", async (page) => {
  mock.mentionViewer = true;
  await page.addInitScript(() => { Date.now = () => Date.parse("2026-11-30T03:00:00Z"); });
  mock.mentionMany = true;
  await ready(page);
  await page.locator("#railMentions").click();
  const rows = page.locator('table[aria-label="人ごとのメンション"] tbody tr');
  await rows.first().waitFor();
  assert.equal(await rows.count(), 12);
  assert.deepEqual(await rows.evaluateAll((all) => all.map((row) => row.querySelectorAll(".mention-count-fill").length)), [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0], "No bar for zero");
  const fits = () => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth && document.querySelector("#mentionBody").scrollWidth <= document.querySelector("#mentionBody").clientWidth);
  const widths = [[1440, 1000, "desktop"], [1024, 768, "tablet"], [390, 844, "mobile"]];
  for (const [width, height, name] of widths) {
    await page.setViewportSize({ width, height });
    assert.ok(await fits(), `The table fits at ${width}`);
    await shot(page, `mentions-overview-${name}`);
  }
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.locator('[data-user-id="UMENTIONP0"]').click();
  const columns = page.locator(".mention-chart-column");
  await columns.first().waitFor();
  assert.equal(await columns.count(), 12);
  assert.equal(await page.locator(".mention-chart.is-dense").count(), 0);
  assert.deepEqual(await page.locator(".mention-chart-axis span").allTextContents(), ["9/7", "9/14", "9/21", "9/28", "10/5", "10/12", "10/19", "10/26", "11/2", "11/9", "11/16", "11/23"]);
  assert.deepEqual(await page.locator(".mention-chart-tick").allTextContents(), ["0", "10", "20", "30"]);
  assert.deepEqual(await page.locator(".mention-chart-value").allTextContents(), ["9", "14", "6", "11", "17", "22", "13", "8", "19", "25", "21"]);
  // No label runs into the next one, and nothing leaves the chart.
  const apart = () => page.locator(".mention-chart-axis span").evaluateAll((all) => {
    const boxes = all.filter((label) => label.textContent && getComputedStyle(label).visibility !== "hidden").map((label) => { const range = document.createRange(); range.selectNodeContents(label); return range.getBoundingClientRect(); });
    return boxes.every((box, index) => !index || box.left >= boxes[index - 1].right);
  });
  for (const [width, height, name] of widths) {
    await page.setViewportSize({ width, height });
    assert.ok(await fits(), `The person page fits at ${width}`);
    assert.ok(await apart(), `The week labels stay apart at ${width}`);
    await columns.nth(10).hover();
    assert.equal(await page.locator(".mention-chart-readout").textContent(), "2026/11/16 の週　25 件");
    await shot(page, `mentions-person-${name}`);
  }
  // A year: the months on the axis, the counts by pointing.
  mock.mentionMany = "year";
  await page.locator("#mentionReload").click();
  await page.locator(".mention-chart.is-dense").waitFor();
  assert.equal(await columns.count(), 53);
  assert.equal(await page.locator(".mention-chart-value").evaluateAll((all) => all.filter((value) => value.getClientRects().length).length), 0);
  assert.deepEqual((await page.locator(".mention-chart-axis span").allTextContents()).filter(Boolean), ["12月", "1月", "2月", "3月", "4月", "5月", "6月", "7月", "8月", "9月", "10月", "11月"]);
  for (const [width, height, name] of [widths[2], widths[0]]) {
    await page.setViewportSize({ width, height });
    assert.ok(await fits(), `A year fits at ${width}`);
    assert.ok(await apart(), `The month labels stay apart at ${width}`);
    await columns.nth(52).click();
    assert.equal(await page.locator(".mention-chart-readout").textContent(), "2026/11/23 の週　22 件");
    await shot(page, `mentions-person-year-${name}`);
  }
});

browserCheck("mention statistics: late answers, errors, the end of the session and a narrow screen", async (page) => {
  mock.mentionViewer = true;
  await ready(page);
  const held = hold("mentions");
  await page.locator("#railMentions").click();
  await arrived(held);
  await page.locator("#homeView").click();
  held.release();
  await settle(page);
  assert.equal(await page.locator("#mentionBody > *").count(), 0, "A late answer is dropped");
  mock.mentionStatus = 503;
  await page.locator("#railMentions").click();
  await page.waitForFunction(() => document.querySelector("#mentionStatus").dataset.state === "error");
  assert.ok(!(await page.locator("body").textContent()).includes("UNTRUSTED_SYNTHETIC_ERROR"));
  mock.mentionStatus = 200; mock.mentionEmpty = true;
  await page.locator("#mentionReload").click();
  await page.getByText("この期間のメンションはありません。").waitFor();
  mock.mentionEmpty = false;
  await page.setViewportSize({ width: 390, height: 844 });
  await page.locator("#mentionReload").click();
  await page.locator('[data-user-id="UMENTIONBEN"]').waitFor();
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), "Only the table scrolls sideways");
  assert.ok(await page.evaluate(() => document.querySelector("#mentionBody").scrollWidth <= document.querySelector("#mentionBody").clientWidth), "Nothing scrolls sideways");
  // Each row is a block with the headings beside the values.
  assert.equal(await page.locator('table[aria-label="人ごとのメンション"] tbody tr').first().evaluate((row) => getComputedStyle(row.cells[2], "::before").content), '"返信をした割合"');
  assert.equal(await page.locator('table[aria-label="人ごとのメンション"]').getByRole("row").count(), 4, "The rows are still rows");
  await shot(page, "mentions-overview-small-mobile");
  await page.locator('[data-user-id="UMENTIONBEN"]').click();
  await page.locator('table[aria-label="チャンネルごと"]').waitFor();
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), "The person page fits too");
  assert.ok(await page.locator("#mentionBack").isVisible());
  await shot(page, "mentions-person-small-mobile");
  mock.mentionStatus = 401;
  await page.locator("#mentionReload").click();
  await welcome(page);
  await noPrivateDOM(page);
  assert.equal(await page.locator("#mentionBody").textContent(), "");
  assert.equal(await page.locator("#mentionTitle").textContent(), "メンション");
});

browserCheck("mention statistics: someone who is not a listed viewer gets no button and no request", async (page) => {
  await ready(page);
  const absent = async () => {
    assert.ok(await page.locator("#railMentions").isHidden());
    assert.equal(await page.getByRole("button", { name: /メンション/ }).count(), 0, "Not offered to assistive technology either");
    assert.ok(await page.locator("#mentionView").isHidden());
    assert.ok(await page.locator("#messageList").isVisible());
  };
  await absent();
  // Even a scripted click, an address or a stored history entry does not open it.
  await page.locator("#railMentions").evaluate((button) => button.click());
  await settle(page);
  await absent();
  await page.evaluate(() => { history.pushState({ slacklogger: "panel", panel: "mentions" }, "", "/#mentions"); dispatchEvent(new PopStateEvent("popstate", { state: history.state })); });
  await page.reload();
  await openRecent(page, M.a.id);
  await absent();
  // Only the server's own boolean counts.
  for (const flag of [false, "true", 1, null]) {
    mock.meOverride = { ...accountMe("a"), mention_stats: flag };
    await page.reload();
    await openRecent(page, M.a.id);
    await absent();
  }
  await shot(page, "mentions-not-viewer-desktop");
  await page.setViewportSize({ width: 390, height: 844 });
  await settle(page);
  assert.ok(await page.locator("#railMentions").isHidden());
  await shot(page, "mentions-not-viewer-mobile");
  assert.ok(mock.requests.every((request) => !/\/mentions(\/|$)/.test(request.path)), "No mention request");
});

browserCheck("mention statistics: removal from the list closes the view when the sign-in is checked again", async (page) => {
  mock.mentionViewer = true;
  await ready(page);
  await page.locator("#railMentions").click();
  await page.locator('table[aria-label="人ごとのメンション"] tbody tr').first().waitFor();
  mock.mentionViewer = false;
  const asked = mock.requests.filter((request) => /\/mentions(\/|$)/.test(request.path)).length;
  await visibility(page, "hidden"); await visibility(page, "visible");
  await page.locator("#messageList").waitFor({ state: "visible" });
  assert.ok(await page.locator("#railMentions").isHidden());
  assert.ok(await page.locator("#mentionView").isHidden());
  assert.equal(await page.locator("#mentionBody").textContent(), "");
  assert.equal(mock.requests.filter((request) => /\/mentions(\/|$)/.test(request.path)).length, asked, "No further request");
  // Added again, the button comes back.
  mock.mentionViewer = true;
  await visibility(page, "hidden"); await visibility(page, "visible");
  await page.locator("#railMentions").waitFor({ state: "visible" });
});
