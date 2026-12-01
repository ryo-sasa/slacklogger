"use strict";

// Live D0 only; no mock fulfillment, dependency installation, server or tunnel.
// Preparation check: node browser_live_test.cjs --self-test
// Operator execution AFTER the WSL owner verifies the fixed source bundle:
// SLACKLOGGER_MODE=d0 PLAYWRIGHT_MODULE_PATH=<installed-module> node browser_live_test.cjs \
//   --operator-approved-d0 --url http://127.0.0.1:<port>/ \
//   --expected-snapshot <full-lowercase-64hex> --token-file <new-owner-file> \
//   --parent-ts <collector-parent-seconds.ffffff>
// Token values are NEVER arguments/environment inputs. File must be a new
// owner-created 0600 regular file in a NEW 0700 directory directly under ROOT.
// NEWness and synthetic dataset/source provenance are operator responsibilities;
// timestamps and expected snapshot are assertions, not API attestation.
// Without --parent-ts, exactly one visible parent WITH replies must exist.
// For collector datasets supply its timestamp explicitly (not the seed parent).
// This harness does not create credentials/artifacts, print paths/payloads, or
// claim collector health. Pending files are metadata only; semantic 503 is valid.
// Screenshot output is deliberately unsupported. All results are safe counters,
// labels, hashes and exit codes. No actor B token is necessary for this scope.
const fs = require("node:fs");
const fsp = require("node:fs/promises");
const path = require("node:path");
const crypto = require("node:crypto");
const ROOT = "/private/var/folders/q8/85n6wc7n2zq4_6kv8pl4bqlm0000gn/T/opencode";
const W = "11111111-1111-4111-8111-111111111111";
const C = "22222222-2222-4222-8222-222222222222";
const OTHER = "99999999-9999-4999-8999-999999999999";
const UUID = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const TS = /^(0|[1-9]\d*)\.\d{6}$/;
function ensure(value) { if (!value) throw new Error("safe-contract-failure"); }
function config(args, env) {
  const options = {};
  for (let i = 0; i < args.length; i += 1) {
    const key = args[i];
    ensure(["--operator-approved-d0", "--url", "--expected-snapshot", "--token-file", "--parent-ts"].includes(key) && !(key in options));
    if (key === "--operator-approved-d0") options[key] = true;
    else { ensure(i + 1 < args.length && !args[i + 1].startsWith("--")); options[key] = args[++i]; }
  }
  ensure(env.SLACKLOGGER_MODE === "d0" && options["--operator-approved-d0"] === true);
  ensure(!env.DEBUG && !env.PWDEBUG && !env.NODE_OPTIONS && !env.NODE_DEBUG);
  ensure(!Object.keys(env).some(key => /(?:BEARER|AUTH_TOKEN|SESSION_TOKEN|SLACKLOGGER_TOKEN$)/i.test(key)));
  const url = options["--url"];
  ensure(typeof url === "string" && /^http:\/\/127\.0\.0\.1:[1-9]\d{0,4}\/$/.test(url));
  const parsed = new URL(url);
  const port = Number(url.match(/:(\d+)\/$/)[1]);
  ensure(port <= 65535 && parsed.href === url);
  ensure(/^[a-f0-9]{64}$/.test(options["--expected-snapshot"] || ""));
  const file = options["--token-file"];
  ensure(typeof file === "string" && file === path.normalize(file) && path.isAbsolute(file));
  ensure(path.dirname(path.dirname(file)) === ROOT && /^[a-zA-Z0-9_-]+$/.test(path.basename(path.dirname(file))) && /^[a-zA-Z0-9_.-]+$/.test(path.basename(file)));
  ensure(!options["--parent-ts"] || TS.test(options["--parent-ts"]));
  return { url, snapshot: options["--expected-snapshot"], file, parentTs: options["--parent-ts"] };
}
function metadata(stat, directory, uid) {
  ensure(!stat.isSymbolicLink() && stat.uid === uid && (stat.mode & 0o7777) === (directory ? 0o700 : 0o600));
  ensure(directory ? stat.isDirectory() : stat.isFile() && stat.nlink === 1 && stat.size > 0 && stat.size <= 4096);
}
function same(a, b) { return ["dev", "ino", "uid", "mode", "size", "mtimeMs", "ctimeMs"].every(key => a[key] === b[key]); }
async function readToken(file) {
  const uid = process.getuid();
  // Refuse symlinks in EVERY ancestor, including the approved root.
  let current = path.parse(file).root;
  for (const part of path.dirname(file).split(path.sep).filter(Boolean)) {
    current = path.join(current, part);
    const stat = await fsp.lstat(current);
    ensure(stat.isDirectory() && !stat.isSymbolicLink());
  }
  const directory = path.dirname(file);
  const beforeDir = await fsp.lstat(directory);
  const before = await fsp.lstat(file);
  metadata(beforeDir, true, uid); metadata(before, false, uid);
  ensure(await fsp.realpath(directory) === directory && await fsp.realpath(file) === file);
  const handle = await fsp.open(file, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW | fs.constants.O_NONBLOCK);
  const bytes = Buffer.alloc(4097);
  try {
    const opened = await handle.stat(); metadata(opened, false, uid); ensure(same(before, opened));
    const { bytesRead } = await handle.read(bytes, 0, bytes.length, 0);
    ensure(bytesRead === opened.size && bytesRead <= 4096);
    ensure(same(opened, await handle.stat()) && same(opened, await fsp.lstat(file)) && same(beforeDir, await fsp.lstat(directory)));
    ensure(await fsp.realpath(file) === file);
    const value = bytes.subarray(0, bytesRead).toString("latin1");
    ensure(/^[\x21-\x7e]{1,4096}$/.test(value));
    return value;
  } finally { bytes.fill(0); await handle.close(); }
}
function summary(snapshot, checks, counters, exit) {
  return { expectedSnapshot: /^[a-f0-9]{64}$/.test(snapshot || "") ? snapshot : null,
    harnessSha256: crypto.createHash("sha256").update(fs.readFileSync(__filename)).digest("hex"),
    checks: checks.map(item => ({ label: item.label, passed: item.passed === true })),
    counters: { external: counters.external || 0, unexpected: counters.unexpected || 0, pageErrors: counters.pageErrors || 0 }, exit };
}
function allowed(url, origin) {
  if (url.origin !== origin || url.username || url.password || url.hash) return false;
  if (["/", "/app.js", "/style.css", "/favicon.ico"].includes(url.pathname)) return !url.search;
  if (url.pathname === "/api/v1/me") return !url.search;
  return /^\/api\/v1\/workspaces\/[a-f0-9-]{36}\/(?:status|search|channels(?:\/[a-f0-9-]{36}\/messages)?|messages\/[a-f0-9-]{36}\/thread|files\/[a-f0-9-]{36}\/content)$/.test(url.pathname)
    && [...url.searchParams.keys()].every(key => ["limit", "cursor"].includes(key));
}
async function live(cfg, checks, counters) {
  let token = null;
  let browser;
  let context;
  const origin = new URL(cfg.url).origin;
  const record = (label, value) => { checks.push({ label, passed: Boolean(value) }); ensure(value); };
  try {
    token = await readToken(cfg.file);
    let playwright;
    for (const name of [process.env.PLAYWRIGHT_MODULE_PATH, "playwright", "playwright-core"].filter(Boolean)) {
      try { playwright = require(name); break; } catch { /* Installed only. */ }
    }
    ensure(playwright);
    browser = await playwright.chromium.launch({ headless: true, timeout: 15000,
      ...(process.env.UI_TEST_BROWSER_EXECUTABLE ? { executablePath: process.env.UI_TEST_BROWSER_EXECUTABLE } : { channel: "chrome" }) });
    context = await browser.newContext({ viewport: { width: 1440, height: 1000 }, reducedMotion: "reduce" });
    context.setDefaultTimeout(8000); context.setDefaultNavigationTimeout(10000);
    // Abort unexpected traffic, but NEVER fulfill/intercept actual API responses.
    await context.route("**/*", route => {
      let url; try { url = new URL(route.request().url()); } catch { counters.unexpected++; return route.abort(); }
      if (url.origin !== origin) { counters.external++; return route.abort(); }
      if (!allowed(url, origin)) { counters.unexpected++; return route.abort(); }
      return route.continue();
    });
    const page = await context.newPage();
    page.on("pageerror", () => { counters.pageErrors++; });
    const api = async (suffix, options = {}, authenticated = true) => {
      ensure(allowed(new URL(`${origin}/api/v1/${suffix}`), origin));
      const response = await context.request.fetch(`${origin}/api/v1/${suffix}`, {
        method: options.body ? "POST" : "GET", timeout: 8000, maxRedirects: 0,
        headers: { Accept: "application/json", ...(authenticated ? { Authorization: `Bearer ${token}` } : {}) },
        ...(options.body ? { data: options.body } : {}),
      });
      try {
        const status = response.status();
        if (status !== 200 || options.bytes) return { status };
        ensure((await response.body()).length <= 2 * 1024 * 1024);
        return { status, data: await response.json() };
      } finally { await response.dispose(); }
    };
    await page.goto(cfg.url);
    record("ui-render-only", await page.locator("#searchForm").count() === 1);
    record("anonymous-api-denied", (await api("me", {}, false)).status === 401);
    record("anonymous-timeline-denied", (await api(`workspaces/${W}/channels/${C}/messages?limit=50`, {}, false)).status === 401);
    const me = await api("me");
    record("authenticated-api-identity", me.status === 200 && UUID.test(me.data.id) && me.data.workspaces.some(workspace => workspace.id === W));
    await page.locator("#tokenFile").setInputFiles({ name: "session.token", mimeType: "text/plain", buffer: Buffer.from(token, "ascii") });
    await page.waitForFunction(() => document.querySelector("#authStatus").dataset.state === "ready" && document.querySelector("#workspaceList button"));
    record("identity-dom-matches-api", await page.locator("#principalName").textContent() === me.data.display_name);
    await page.locator(`#workspaceList button[data-choice-id="${W}"]`).click();
    const channels = await api(`workspaces/${W}/channels?limit=200`);
    record("fixture-channel-api", channels.status === 200 && channels.data.items.some(channel => channel.id === C));
    await page.locator(`#channelList button[data-choice-id="${C}"]`).waitFor();
    await page.locator(`#channelList button[data-choice-id="${C}"]`).click();
    const timeline = await api(`workspaces/${W}/channels/${C}/messages?limit=200`);
    record("timeline-api", timeline.status === 200 && timeline.data.items.length >= 2 && !timeline.data.next_cursor);
    const candidates = timeline.data.items.filter(message => message.workspace_id === W && message.channel_id === C && !message.source.thread_ts && Number(message.thread.stored_reply_count) > 0 && (!cfg.parentTs || message.source.ts === cfg.parentTs));
    record("unambiguous-parent-source", candidates.length === 1 && UUID.test(candidates[0].id));
    const parent = candidates[0];
    const card = page.locator(`#messageList article[data-message-id="${parent.id}"]`);
    await card.waitFor();
    record("timeline-dom-matches-api", await card.locator(".message-text").textContent() === parent.body.text);
    const thread = await api(`workspaces/${W}/messages/${parent.id}/thread?limit=200`);
    record("parent-and-replies-api", thread.status === 200 && !thread.data.parent_missing && thread.data.parent?.id === parent.id && thread.data.replies.items.length > 0);
    await card.locator(".message-actions button").click();
    await page.locator(`#threadView article[data-message-id="${parent.id}"]`).waitFor();
    const reply = thread.data.replies.items[0];
    ensure(UUID.test(reply.id) && reply.workspace_id === W && reply.channel_id === C && reply.source.thread_ts === parent.source.ts);
    await page.locator(`#threadView article[data-message-id="${reply.id}"]`).waitFor();
    record("thread-dom-matches-api", await page.locator(`#threadView article[data-message-id="${reply.id}"] .message-text`).textContent() === reply.body.text);
    record("cross-scope-denied", [403, 404].includes((await api(`workspaces/${OTHER}/channels/${C}/messages?limit=50`)).status));
    const query = parent.body.text; ensure(typeof query === "string" && query.trim() && query.length <= 2000);
    const seconds = Number(parent.source.ts.split(".")[0]); ensure(Number.isSafeInteger(seconds));
    const from = new Date((seconds - 60) * 1000).toISOString();
    const to = new Date((seconds + 60) * 1000).toISOString();
    const request = { query, mode: "literal", channel_ids: [C], sender_ids: [], from, to, limit: 100, cursor: null };
    const found = await api(`workspaces/${W}/search`, { body: request });
    record("literal-period-api", found.status === 200 && found.data.items.some(hit => hit.message.id === parent.id));
    await page.locator("#searchFilters").evaluate(node => { node.open = true; });
    // Evaluate only time conversion in the browser's local timezone.
    const dates = await page.evaluate(({ from, to }) => {
      const local = value => { const d = new Date(value); const p = n => String(n).padStart(2, "0"); return `${d.getFullYear()}-${p(d.getMonth()+1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}`; };
      return [local(from), local(to)];
    }, { from, to });
    await page.locator("#fromTime").fill(dates[0]); await page.locator("#toTime").fill(dates[1]);
    await page.locator("#searchQuery").fill(query);
    const searchResponse = page.waitForResponse(response => response.url() === `${origin}/api/v1/workspaces/${W}/search` && response.request().method() === "POST", { timeout: 8000 });
    await page.locator("#searchForm button[type=submit]").click();
    ensure((await searchResponse).status() === 200);
    await page.waitForFunction(() => document.querySelector("#messageList").getAttribute("aria-busy") === "false");
    record("literal-period-dom", await page.locator(`#messageList article[data-message-id="${parent.id}"]`).count() === 1);
    const semantic = await api(`workspaces/${W}/search`, { body: { ...request, mode: "semantic" } });
    const status = await api(`workspaces/${W}/status`);
    record("semantic-truthful", semantic.status === 503 || semantic.status === 200 && status.status === 200 && status.data.semantic_ready === true && semantic.data.executed_modes.includes("semantic"));
    let pending = 0;
    for (const message of timeline.data.items) for (const file of message.files || []) {
      if (file.state !== "ready") {
        ensure(UUID.test(file.id)); pending++;
        const content = await api(`workspaces/${W}/files/${file.id}/content`, { bytes: true });
        ensure(content.status === 503);
      }
    }
    record("attachment-metadata-only", pending > 0);
    record("desktop-three-columns", await page.locator(".app-grid").evaluate(node => getComputedStyle(node).gridTemplateColumns.split(/\s+/).length === 3));
    await page.setViewportSize({ width: 390, height: 844 });
    await page.waitForFunction(() => document.querySelector("#navigationPane").inert);
    await page.locator("#openNavigation").click();
    record("mobile-drawer", await page.locator("#navigationPane").getAttribute("aria-modal") === "true");
    await page.keyboard.press("Escape"); await page.locator("#openDetails").click();
    record("mobile-thread", await page.locator("#detailPane").getAttribute("aria-modal") === "true");
    await page.keyboard.press("Escape");
    await page.locator("#clearToken").click();
    record("logout-dom-cleared", await page.locator("#messageList article").count() === 0 && await page.locator("#tokenFile").inputValue() === "" && await page.locator("#searchQuery").inputValue() === "");
    record("logout-memory-cleared", await page.evaluate(() => state.tokens.a === null && state.tokens.b === null && state.controllers.size === 0 && state.threadMessageId === null));
    record("logout-anonymous-401", (await api("me", {}, false)).status === 401);
    record("no-external-or-page-errors", counters.external === 0 && counters.unexpected === 0 && counters.pageErrors === 0);
  } finally {
    token = null;
    try { await context?.close(); } finally { await browser?.close(); }
  }
}
function selfTest() {
  let count = 0;
  const args = ["--operator-approved-d0", "--url", "http://127.0.0.1:18889/", "--expected-snapshot", "a".repeat(64), "--token-file", `${ROOT}/new-owner/session.token`];
  const reject = fn => { let rejected = false; try { fn(); } catch { rejected = true; } ensure(rejected); count++; };
  config(args, { SLACKLOGGER_MODE: "d0" }); count++;
  for (const url of ["http://localhost:18889/", "http://127.0.0.1:0/", "http://127.0.0.1:080/", "http://127.0.0.1:80/", "http://127.0.0.1:65536/", "http://[::1]:18889/", "http://127.0.0.1:18889/?q=x", "http://127.0.0.1:18889/#x", "http://u@127.0.0.1:18889/", "http://127.0.0.1:18889/api", "http://127.0.0.1:18889"]) {
    const copy = [...args]; copy[2] = url; reject(() => config(copy, { SLACKLOGGER_MODE: "d0" }));
  }
  reject(() => config(args, {})); reject(() => config(args.slice(1), { SLACKLOGGER_MODE: "d0" }));
  reject(() => config([...args, "--bearer", "secret"], { SLACKLOGGER_MODE: "d0" }));
  reject(() => config([...args, "--url", "http://127.0.0.1:18889/"], { SLACKLOGGER_MODE: "d0" }));
  reject(() => config([...args, "--parent-ts", "1.2"], { SLACKLOGGER_MODE: "d0" }));
  reject(() => config(args, { SLACKLOGGER_MODE: "d0", DEBUG: "pw:api" }));
  reject(() => config(args, { SLACKLOGGER_MODE: "d0", AUTH_TOKEN: "secret" }));
  for (const file of ["/tmp/session.token", `${ROOT}/session.token`, `${ROOT}/new-owner/../session.token`, `${ROOT}/new-owner/nested/session.token`]) {
    const copy = [...args]; copy[6] = file; reject(() => config(copy, { SLACKLOGGER_MODE: "d0" }));
  }
  for (const snapshot of ["a".repeat(63), "A".repeat(64), "g".repeat(64)]) { const copy = [...args]; copy[4] = snapshot; reject(() => config(copy, { SLACKLOGGER_MODE: "d0" })); }
  const stat = { uid: 1, mode: 0o600, nlink: 1, size: 20, isSymbolicLink: () => false, isFile: () => true, isDirectory: () => false };
  metadata(stat, false, 1); count++;
  metadata({ ...stat, mode: 0o700, isDirectory: () => true }, true, 1); count++;
  for (const extra of [{ uid: 2 }, { mode: 0o644 }, { mode: 0o4600 }, { nlink: 2 }, { size: 4097 }, { size: 0 }, { isSymbolicLink: () => true }, { isFile: () => false }]) reject(() => metadata({ ...stat, ...extra }, false, 1));
  reject(() => metadata({ ...stat, mode: 0o755, isDirectory: () => true }, true, 1));
  ensure(!same({ ino: 1 }, { ino: 2 })); count++;
  ensure(!allowed(new URL("http://external.invalid/"), "http://127.0.0.1:18889")); count++;
  ensure(!allowed(new URL("http://127.0.0.1:18889/api/v1/me?token=secret"), "http://127.0.0.1:18889")); count++;
  ensure(!JSON.stringify(summary(null, [{ label: "safe", passed: true, body: "SECRET" }], { body: "SECRET" }, 0)).includes("SECRET")); count++;
  return count;
}
(async () => {
  const checks = []; const counters = { external: 0, unexpected: 0, pageErrors: 0 }; let snapshot = null; let exit = 1;
  try {
    if (process.argv.slice(2).length === 1 && process.argv[2] === "--self-test") {
      const count = selfTest(); checks.push({ label: `portable-contract-${count}`, passed: true }); exit = 0;
    } else {
      const cfg = config(process.argv.slice(2), process.env); snapshot = cfg.snapshot;
      await live(cfg, checks, counters); exit = 0;
    }
  } catch { checks.push({ label: "bounded-operation-failed", passed: false }); }
  process.stdout.write(JSON.stringify(summary(snapshot, checks, counters, exit)) + "\n");
  process.exitCode = exit;
})();
