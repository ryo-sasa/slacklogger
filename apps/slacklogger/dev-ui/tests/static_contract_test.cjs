"use strict";

// Dependency-free supplementary asset checks; Rust router/CSP tests remain
// the formal server-side contract. Run with Node 18+ (no installs required).
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { test } = require("node:test");

const root = path.resolve(__dirname, "..");
const html = fs.readFileSync(path.join(root, "index.html"), "utf8");
const script = fs.readFileSync(path.join(root, "app.js"), "utf8");
const css = fs.readFileSync(path.join(root, "style.css"), "utf8");

test("assets remain separate, local and compatible with strict CSP", () => {
  assert.ok(html.includes('<script defer src="/app.js"></script>'), "Application script stays a separate same-origin asset");
  assert.ok(html.includes('<link rel="stylesheet" href="/style.css">'), "Styles stay a separate same-origin asset");
  assert.ok(html.includes('method="post" action="/"'), "No-JS form fallback does not put a query in URL");
  assert.ok(!/<script(?:\s[^>]*)?>(?!\s*<\/script>)/i.test(html), "No inline scripting");
  assert.ok(!/\son[a-z]+\s*=|\sstyle\s*=/i.test(html), "No inline event handlers or styles");
  for (const asset of [html, script, css]) {
    assert.ok(!/https?:\/\/|@import\b/.test(asset), "No external assets, imports or remote endpoints");
  }
  assert.doesNotThrow(() => new vm.Script(script), "Application JavaScript parses without execution");
});

test("DOM bindings are unique and backed by actual elements", () => {
  const ids = [...html.matchAll(/\bid="([^"]+)"/g)].map((match) => match[1]);
  assert.ok(new Set(ids).size === ids.length, "Element IDs are unique");
  const idSet = new Set(ids);
  for (const match of script.matchAll(/element\("([^"]+)"\)/g)) {
    assert.ok(idSet.has(match[1]), "Every literal JavaScript element binding exists in the HTML");
  }
  for (const match of html.matchAll(/\b(?:for|aria-controls|aria-labelledby|aria-describedby)="([^"]+)"/g)) {
    assert.ok(match[1].split(/\s+/).every((id) => idSet.has(id)), "Labels and control relationships target existing elements");
  }
});

test("token and rendering guards remain intact", () => {
  assert.ok(script.includes('headers.set("Authorization", `Bearer ${token}`)'), "Requests retain Bearer authentication");
  for (const forbidden of [/localStorage/, /sessionStorage/, /console\./, /innerHTML/, /outerHTML/, /insertAdjacentHTML/, /document\.write/]) {
    assert.ok(!forbidden.test(script), "No credential persistence, raw logging or HTML insertion");
  }
  for (const option of ['credentials: "omit"', 'cache: "no-store"', 'mode: "same-origin"', 'redirect: "error"', 'referrerPolicy: "no-referrer"']) {
    assert.ok(script.includes(option), "Fetch retains browser security options");
  }
  assert.ok(!/searchParams\.set\(["'](?:token|query)["']/.test(script), "Credentials and search terms never become URL parameters");
  assert.ok(!/synthetic-|mock-|TOKEN_A|TOKEN_B/.test(script), "Runtime does not contain test fixture identities or messages");
  assert.ok(script.includes('body.textContent =') && script.includes('button.textContent ='), "Untrusted content stays text-only");
  assert.ok(script.includes('window.addEventListener("pagehide", clearMemoryOnPageHide)'), "Memory is cleared when leaving the page");
});

test("read-only design honestly separates collector proposals from archive counts", () => {
  for (const label of ["閲覧専用", "D0・合成データのみ", "G05 未合格", "R0 NO-GO", "取得設定案", "実行中の設定ではありません", "監視API未提供", "収集の完全性を保証しません"]) {
    assert.ok(html.includes(label), "Safety and monitoring limitations stay explicit");
  }
  assert.ok(!/<textarea\b|contenteditable\s*=/.test(html), "There is no posting composer");
  for (const color of ["#3b263f", "#2b1e31", "#f7f6f8", "#29252d", "#237c73"]) {
    assert.ok(css.includes(color), "The archive's intended palette is retained");
  }
  assert.ok(css.includes("Avenir Next") && css.includes("ui-monospace"), "Label and metadata typography use only local fonts");
  assert.ok(css.includes(":focus-visible") && css.includes("prefers-reduced-motion: reduce"), "Keyboard focus and reduced motion are supported");
  assert.ok(css.includes("max-width: 900px") && script.includes('window.matchMedia("(max-width: 900px)")'), "CSS and dialog accessibility share a breakpoint");
});
