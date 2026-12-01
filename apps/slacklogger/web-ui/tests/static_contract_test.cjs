"use strict";

// Source-only checks; no listener, browser, database or external service.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const test = require("node:test");
const root = path.resolve(__dirname, "..");
const read = (name) => fs.readFileSync(path.join(root, name), "utf8");

test("standalone scripts parse and HTML loads only the fixed same-origin assets", () => {
  for (const name of ["app.js", "slack-mrkdwn.js", "emoji-data.js"]) new vm.Script(read(name), { filename: name });
  const html = read("index.html");
  const scripts = [...html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)];
  assert.equal(scripts.length, 3);
  assert.deepEqual(scripts.map((match) => match[1].match(/\bsrc="([^"]+)"/)?.[1]).sort(), ["/app.js", "/emoji-data.js", "/slack-mrkdwn.js"]);
  assert.ok(scripts.every((match) => !match[2].trim()));
  assert.doesNotMatch(html, /\son\w+\s*=|<style\b|\sstyle\s*=|<base\b/i);
  assert.match(html, /href="\/style\.css"/);
  assert.doesNotMatch(read("style.css"), /@import|url\(\s*["']?(?:https?:|\/\/)/i);
});

test("welcome is a native empty POST with no browser credential inputs", () => {
  const html = read("index.html");
  const form = [...html.matchAll(/<form\b([^>]*)>([\s\S]*?)<\/form>/gi)].find((match) => /id="loginForm"/.test(match[1]));
  assert.ok(form, "Login form exists");
  assert.match(form[1], /method="post"/i);
  assert.match(form[1], /action="\/auth\/slack\/start"/);
  assert.doesNotMatch(form[2], /<(?:input|select|textarea)\b|\bname\s*=/i);
  assert.match(form[2], /id="loginButton"/);
  for (const id of ["welcomeView", "welcomeStatus", "retrySession", "archiveView"]) assert.ok(html.includes(`id="${id}"`));
  assert.doesNotMatch(html, /type="(?:password|file)"|id="(?:tokenFile|profileSelect|connectLocalSession)"/);
});

test("UI source has no persistence, bearer construction or local-session bridge", () => {
  const script = read("app.js") + read("slack-mrkdwn.js") + read("emoji-data.js");
  assert.doesNotMatch(script, /\b(?:localStorage|sessionStorage|indexedDB)\s*[.(\[]|document\s*\.\s*cookie|\b(?:Authorization|authorization)\s*[:=]|Bearer\s+\$|\/local-session/);
  assert.doesNotMatch(script, /\.innerHTML\s*=|\.outerHTML\s*=|insertAdjacentHTML\s*\(|\beval\s*\(/);
  assert.match(script, /\/auth\/slack\/config/);
  assert.match(script, /pageshow/);
});

test("account confirmation and session details have visible semantic workspace labels", () => {
  const html = read("index.html");
  for (const id of ["confirmationWorkspace", "principalWorkspace"]) {
    assert.match(html, new RegExp(`<dl class="account-workspace"><dt>ワークスペース</dt><dd id="${id}"></dd></dl>`));
  }
  assert.match(html, /id="connectionBadge"[^>]*><span id="connectionName">ログイン状態<\/span><span id="connectionWorkspace" hidden><\/span>/);
  assert.match(html, /id="accountConfirmation"[^>]*\bhidden/);
  assert.doesNotMatch(html, /id="(?:confirmationWorkspace|principalWorkspace|connectionWorkspace)"[^>]*>[^<]+</);
});

// Execute the actual account functions without event binding, startup fetches,
// timers or a browser. Stub only unrelated panel/thread presentation boundaries.
function accountHarness() {
  const elements = new Map();
  const fakeElement = () => ({ textContent: "", hidden: false, disabled: false, open: false, dataset: {}, attributes: {},
    querySelector: () => null, querySelectorAll: () => [], replaceChildren() {}, append() {}, contains: () => false, focus() {},
    classList: { add() {}, remove() {} },
    setAttribute(name, value) { this.attributes[name] = value; }, getAttribute(name) { return this.attributes[name] ?? null; }, removeAttribute(name) { delete this.attributes[name]; } });
  const element = (id) => { if (!elements.has(id)) elements.set(id, fakeElement()); return elements.get(id); };
  const context = vm.createContext({
    document: { getElementById: element, createElement: fakeElement, visibilityState: "visible" },
    window: { matchMedia: () => ({ matches: false }), clearTimeout() {} }, location: { hash: "#account" },
  });
  const script = read("app.js"), binding = script.indexOf('element("loginForm").addEventListener("submit"');
  assert.ok(binding > 0, "Account functions precede the event bindings");
  new vm.Script(script.slice(0, binding), { filename: "app.js" }).runInContext(context);
  vm.runInContext("closeMobilePanel = resetThreadView = updateViewTabs = () => {};", context);
  return { element, run: (code) => vm.runInContext(code, context), setMe(me) {
    context.fixtureMe = me; vm.runInContext("state.me = fixtureMe;", context);
  } };
}
const syntheticWorkspace = (n) => `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
function syntheticMe(n = 1) {
  return { id: `synthetic-principal-${n}`, display_name: "Not a Slack account name",
    workspaces: [{ id: syntheticWorkspace(n), display_name: `Synthetic archive workspace ${n}` }],
    slack_account: { workspace_id: syntheticWorkspace(n), team_id: `T_SYNTHETIC_${n}`, user_id: `U_SYNTHETIC_${n}`,
      display_name: `Synthetic account ${n}`, workspace_name: `Synthetic login workspace ${n}`, avatar_available: false } };
}

test("workspace fallback uses only this verified account or its exact workspace then labels the Slack ID", () => {
  const harness = accountHarness();
  const resolved = (me) => { harness.setMe(me); assert.ok(harness.run("validAccount(state.me)")); return harness.run("accountWorkspace(state.me)"); };
  const me = syntheticMe();
  me.workspaces.unshift({ id: syntheticWorkspace(2), display_name: "Wrong first workspace" });
  harness.run(`state.selectedWorkspaceId = "${syntheticWorkspace(2)}";`);
  assert.equal(resolved(me), "Synthetic login workspace 1", "Account field wins over archive labels and browsing selection");
  for (const name of [undefined, null, "", "   ", "T_SYNTHETIC_1"]) {
    me.slack_account.workspace_name = name;
    assert.equal(resolved(me), "Synthetic archive workspace 1", "Only the matching workspace supplies a name fallback");
  }
  me.workspaces = [{ id: syntheticWorkspace(2), display_name: "Wrong first workspace" }];
  assert.equal(resolved(me), "Slack ID: T_SYNTHETIC_1", "Unrelated workspace cannot replace the login identity");
  for (const name of [null, "", "   ", "T_SYNTHETIC_1", 123]) {
    me.workspaces = [{ id: syntheticWorkspace(1), display_name: name }];
    assert.equal(resolved(me), "Slack ID: T_SYNTHETIC_1", "Blank or invalid names are not presented as workspace names");
  }
  me.slack_account.workspace_name = 123; harness.setMe(me);
  assert.ok(!harness.run("validAccount(state.me)"), "Malformed account name types still fail closed");
  me.slack_account.workspace_name = null; me.slack_account.team_id = " "; harness.setMe(me);
  assert.ok(!harness.run("validAccount(state.me)"), "A name fallback does not relax verified identity requirements");
});

test("account renderers refresh and clear every workspace label without reusing a previous account", () => {
  const harness = accountHarness();
  harness.setMe(syntheticMe());
  harness.run("showAccountConfirmation(); updatePerson();");
  for (const id of ["confirmationWorkspace", "principalWorkspace"]) assert.equal(harness.element(id).textContent, "Synthetic login workspace 1");
  assert.equal(harness.element("connectionWorkspace").textContent, "ワークスペース: Synthetic login workspace 1");
  assert.equal(harness.element("connectionWorkspace").hidden, false);
  assert.match(harness.element("sessionToggle").attributes["aria-label"], /ワークスペース: Synthetic login workspace 1/);
  harness.run("resetSessionView();");
  for (const id of ["confirmationWorkspace", "principalWorkspace", "connectionWorkspace"]) assert.equal(harness.element(id).textContent, "");
  assert.equal(harness.element("connectionWorkspace").hidden, true);
  for (const id of ["sessionToggle", "connectionBadge"]) assert.equal(harness.element(id).attributes["aria-label"], "ログイン状態を開く");
  const next = syntheticMe(2); next.slack_account.workspace_name = null; next.workspaces = [];
  harness.setMe(next); harness.run("showAccountConfirmation(); updatePerson();");
  for (const id of ["confirmationWorkspace", "principalWorkspace"]) assert.equal(harness.element(id).textContent, "Slack ID: T_SYNTHETIC_2");
  assert.equal(harness.element("connectionWorkspace").textContent, "ワークスペース: Slack ID: T_SYNTHETIC_2");
  assert.doesNotMatch(harness.element("connectionBadge").attributes["aria-label"], /workspace 1|T_SYNTHETIC_1/);
});

test("Wrangler targets this root, keeps proxy disabled and uploads only public root files", () => {
  const configPath = path.resolve(root, "../../../deploy/cloudflare/wrangler.example.toml");
  const config = fs.readFileSync(configPath, "utf8");
  const directory = config.match(/^directory\s*=\s*"([^"]+)"/m)?.[1];
  assert.equal(path.resolve(path.dirname(configPath), directory), root);
  assert.match(config, /PRIVATE_PROXY_ENABLED\s*=\s*"false"/);
  assert.match(config, /run_worker_first\s*=\s*true/);
  assert.match(config, /not_found_handling\s*=\s*"none"/);
  assert.match(config, /html_handling\s*=\s*"none"/);
  const rules = read(".assetsignore").split(/\r?\n/).map((line) => line.trim()).filter((line) => line && !line.startsWith("#"));
  assert.deepEqual(rules, ["**", "!/index.html", "!/app.js", "!/style.css", "!/slack-mrkdwn.js", "!/emoji-data.js", "!/robots.txt", "!/favicon.svg"]);
});

// Mention names: runs the real app.js functions and slack-mrkdwn.js renderer in
// a vm context with a minimal document (no browser, no network, synthetic IDs).
function presentationHarness() {
  const elements = new Map();
  const fakeElement = () => ({ textContent: "", hidden: false, disabled: false, open: false, dataset: {}, attributes: {},
    querySelector: () => null, querySelectorAll: () => [], replaceChildren() {}, append() {}, contains: () => false, focus() {},
    classList: { add() {}, remove() {} },
    setAttribute(name, value) { this.attributes[name] = value; }, getAttribute(name) { return this.attributes[name] ?? null; }, removeAttribute(name) { delete this.attributes[name]; } });
  const element = (id) => { if (!elements.has(id)) elements.set(id, fakeElement()); return elements.get(id); };
  const context = vm.createContext({
    document: { getElementById: element, createElement: fakeElement, visibilityState: "visible" },
    window: { matchMedia: () => ({ matches: false }), clearTimeout() {} }, location: { hash: "#archive" },
  });
  const script = read("app.js"), binding = script.indexOf('element("loginForm").addEventListener("submit"');
  assert.ok(binding > 0, "Functions precede the event bindings");
  new vm.Script(script.slice(0, binding), { filename: "app.js" }).runInContext(context);
  vm.runInContext("closeMobilePanel = resetThreadView = updateViewTabs = () => {};", context);
  new vm.Script(read("slack-mrkdwn.js"), { filename: "slack-mrkdwn.js" }).runInContext(context);
  return { context, run: (code) => vm.runInContext(code, context) };
}
// Minimal DOM: records element tags, classes, titles and text so the tests can
// assert which nodes exist. Text is stored, never parsed as markup.
function fakeDocument() {
  class FakeNode {
    constructor(tagName) { this.tagName = tagName; this.children = []; this.className = ""; this.title = ""; this.attributes = {}; this.text = ""; }
    append(...nodes) { for (const node of nodes) node.parent = this; this.children.push(...nodes); }
    addEventListener(type, listener) { (this.listeners ||= {})[type] = listener; }
    replaceWith(node) { const at = this.parent.children.indexOf(this); node.parent = this.parent; this.parent.children[at] = node; }
    setAttribute(name, value) { this.attributes[name] = value; }
    get textContent() { return this.children.length ? this.children.map(child => child.textContent).join("") : this.text; }
    set textContent(value) { this.children = []; this.text = String(value); }
  }
  return {
    createElement: (tag) => new FakeNode(tag),
    createTextNode: (text) => { const node = new FakeNode("#text"); node.text = String(text); return node; },
    createDocumentFragment: () => new FakeNode("#fragment"),
  };
}
function fakeTags(node, found = []) {
  if (node.tagName && !node.tagName.startsWith("#")) found.push(node.tagName);
  for (const child of node.children || []) fakeTags(child, found);
  return found;
}
function fakeMentions(node, found = []) {
  if (node.tagName === "span" && /\bmessage-mention\b/.test(node.className)) found.push({ text: node.textContent, className: node.className, title: node.title });
  for (const child of node.children || []) fakeMentions(child, found);
  return found;
}
const uuid = (n) => `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
const WS = uuid(31), CH = uuid(32);
function syntheticMessage(n, authorId, authorName, text) {
  return { id: uuid(n), workspace_id: WS, channel_id: CH, source: { team_id: "T_SYNTHETIC", channel_id: "C_SYNTHETIC", ts: `17908${n}.000001`, thread_ts: null },
    author: { slack_user_id: authorId, display_name: authorName }, body: { text, format: "slack_mrkdwn" },
    thread: { parent_missing: false, stored_reply_count: 0 }, files: [], state: "visible", content_version: "synthetic-v1" };
}
function renderMentions(harness, text) {
  harness.context.fakeDoc = fakeDocument(); harness.context.fixtureText = text;
  return fakeMentions(harness.run("window.SlackMessageRenderer.render(fakeDoc, fixtureText, presentationContext())"));
}

test("mention names prefer server user_names, fall back to loaded authors, and stay labelled when unknown", () => {
  const h = presentationHarness();
  h.context.fixtureState = { selectedWorkspaceId: WS, channels: [], threadParent: null, threadReplies: [],
    messages: [syntheticMessage(41, "UMENTIONAUT", "Loaded Author", "synthetic"), syntheticMessage(42, "UMENTIONSRV", "Old Author", "synthetic")] };
  h.run("Object.assign(state, fixtureState); mergeUserNames({ user_names: { UMENTIONSRV: 'Server Name' } });");
  const mentions = renderMentions(h, "<@UMENTIONSRV> <@UMENTIONAUT> <@UMENTIONNONE> <@UMENTIONSRV|label>");
  assert.deepEqual(mentions.map(m => m.text), ["@Server Name", "@Loaded Author", "@名前未取得", "@Server Name"]);
  assert.match(mentions[2].className, /is-unresolved/);
  assert.doesNotMatch(mentions[0].className, /is-unresolved/);
});

test("without user_names the viewer keeps the loaded-author behaviour (older API)", () => {
  const h = presentationHarness();
  h.context.fixtureState = { selectedWorkspaceId: WS, channels: [], threadParent: null, threadReplies: [],
    messages: [syntheticMessage(43, "UMENTIONAUT", "Loaded Author", "synthetic")] };
  h.run("Object.assign(state, fixtureState); mergeUserNames({});");
  assert.deepEqual(renderMentions(h, "<@UMENTIONAUT> <@UMENTIONMISS>").map(m => m.text), ["@Loaded Author", "@名前未取得"]);
});

test("server names are rendered as text only, even when they contain markup", () => {
  const h = presentationHarness();
  const hostile = '<img src="https://external.invalid/track" onerror="window.__executed=true">';
  h.context.fixtureState = { selectedWorkspaceId: WS, channels: [], threadParent: null, threadReplies: [], messages: [] };
  h.run("Object.assign(state, fixtureState);");
  h.context.hostile = hostile;
  h.run("mergeUserNames({ user_names: { UMENTIONHOST: hostile } });");
  h.context.fakeDoc = fakeDocument(); h.context.fixtureText = "<@UMENTIONHOST>";
  const fragment = h.run("window.SlackMessageRenderer.render(fakeDoc, fixtureText, presentationContext())");
  assert.deepEqual(fakeTags(fragment).filter(tag => tag === "img"), []);
  assert.equal(fakeMentions(fragment)[0].text, `@${hostile}`);
  assert.equal(h.run("window.__executed"), undefined);
});

test("user_names merging accepts only valid IDs and non-blank strings and bumps the version on change only", () => {
  const h = presentationHarness();
  h.run("state.userNames = new Map(); state.userNamesVersion = 0;");
  h.run("mergeUserNames({ user_names: { bad: 'x', UVALIDNAME1: '   ', UVALIDNAME2: 5, UVALIDNAME3: ' Name ' } });");
  assert.equal(h.run("JSON.stringify([...state.userNames])"), JSON.stringify([["UVALIDNAME3", "Name"]]));
  const version = h.run("state.userNamesVersion");
  for (const page of [{}, { user_names: [] }, { user_names: null }, null, { user_names: { UVALIDNAME3: "Name" } }]) {
    h.context.fixturePage = page; h.run("mergeUserNames(fixturePage)");
  }
  assert.equal(h.run("state.userNamesVersion"), version, "Unchanged or invalid payloads do not invalidate cards");
  h.run("mergeUserNames({ user_names: { UVALIDNAME3: 'Renamed' } });");
  assert.equal(h.run("state.userNamesVersion"), version + 1);
});

test("presentation context is reused until the snapshot changes and cards keep a stable signature", () => {
  const h = presentationHarness();
  h.context.fixtureState = { selectedWorkspaceId: WS, channels: [], threadParent: null, threadReplies: [],
    messages: Array.from({ length: 500 }, (_, index) => syntheticMessage(100 + index, "UMENTIONAUT", "Loaded Author", "<@UMENTIONAUT>")) };
  h.run("Object.assign(state, fixtureState);");
  const first = h.run("presentationContext()");
  assert.strictEqual(h.run("presentationContext()"), first, "Repeated calls reuse one context");
  const signature = h.run("messageSignature(state.messages[0], {})");
  h.run("state.messages = state.messages.slice();");
  const refreshed = h.run("presentationContext()");
  assert.equal(refreshed.version, first.version, "Same names and channels keep the version");
  assert.equal(h.run("messageSignature(state.messages[0], {})"), signature);
  h.run("state.channels = [{ id: 'x', slack_channel_id: 'CSYNTHETIC1', name: 'renamed' }];");
  assert.ok(h.run("presentationContext()").version > first.version, "A channel change is visible to cards");
  h.run("mergeUserNames({ user_names: { UMENTIONAUT: 'Server Name' } });");
  assert.notEqual(h.run("messageSignature(state.messages[0], {})"), signature, "A changed name invalidates the card");
  h.run("resetSessionView();");
  assert.equal(h.run("state.userNames.size"), 0, "Session reset clears server names");
});

test("the browser renderer and the Rust grammar agree on mention IDs", () => {
  // Same cases as crates/archive-core/src/mentions.rs (SHARED_CASES). Keep in sync.
  const cases = [
    ["hello", []], ["<@UABCDEFGH>", ["UABCDEFGH"]], ["<@UABCDEFGH|Display Name>", ["UABCDEFGH"]],
    ["<@WABCDEFGH>", ["WABCDEFGH"]], ["<@UABCDEFG>", []], ["<@UABCDEFGHIJKLMNOPQRS>", ["UABCDEFGHIJKLMNOPQRS"]],
    ["<@UABCDEFGHIJKLMNOPQRST>", ["UABCDEFGHIJKLMNOPQRST"]], ["<@UABCDEFGHIJKLMNOPQRSTU>", []],
    ["<@uabcdefgh>", []], ["<@XABCDEFGH>", []], ["<@UABCDEFGH|multi\nline>", []], ["<@UABCDEFGH|<nested>>", []],
    ["<@UABCDEFGH", []], ["<@UABCDEFGH><@UABCDEFGH>", ["UABCDEFGH"]],
    ["<@UABCDEFGH> and <@UZYXWVUTS|x>", ["UABCDEFGH", "UZYXWVUTS"]],
    ["<!subteam^SABCDEFGH|group>", []], ["<#CABCDEFGH|general> <!here> <!date^1700000000^{date}|x>", []],
  ];
  const h = presentationHarness();
  h.run("state.messages = []; state.channels = [];");
  for (const [text, expected] of cases) {
    const ids = [...new Set(renderMentions(h, text).map(m => m.title.match(/Slack user ID: ([UW][A-Z0-9]+)/)?.[1]).filter(Boolean))];
    assert.deepEqual(ids, expected, `text: ${JSON.stringify(text)}`);
  }
});

test("presentationContext no longer scans the whole snapshot per message", () => {
  const app = read("app.js");
  assert.doesNotMatch(app, /presentationContext\(message\)/);
  assert.doesNotMatch(read("slack-mrkdwn.js"), /mentionIds/);
});

test("recent window boundary comes from the server and gates the message-list refresh", () => {
  const script = read("app.js");
  // The client never derives the 90-day boundary; it sends the exact value returned by the server.
  assert.match(script, /window: OLDER_WINDOW_PARAM/);
  assert.match(script, /OLDER_WINDOW_PARAM = "older_than_90d"/);
  assert.match(script, /state\.recentCutoff = typeof page\.cutoff === "string" && BOUNDARY_PATTERN\.test\(page\.cutoff\)/);
  assert.match(script, /\{ limit: PAGE_LIMIT, from, cursor \}/);
  // Only the mention statistics' period picker does date arithmetic, in one
  // marked block that never touches the message list's window.
  const blocks = script.split(/\/\/ Mention period dates: (?:begin|end)\./);
  assert.equal(blocks.length, 3);
  assert.doesNotMatch(blocks[1], /recent|cutoff|OLDER_WINDOW|state\./i);
  assert.doesNotMatch(blocks[0] + blocks[2], /Date\.now\(\)\s*-|90\s*\*\s*24|setDate\(|86_?400/);
  // Automatic updates stay off until the recent window has been shown, and the older cursor is never reset by them.
  assert.match(script, /state\.resultKind === "timeline" && !state\.recentOpen && !state\.threadMessageId\) return;/);
  assert.match(script, /state\.selectedChannelId && state\.recentOpen && state\.messages\.length/);
  assert.doesNotMatch(script, /state\.timelineCursor = cursor;/);
  assert.match(script, /LIVE_REFRESH_MS = 60_000/);
  // The status line carries the two agreed wordings and no sort-order note in timeline mode.
  assert.match(script, /3か月より前のメッセージ・古い順、新しいものは下/);
  assert.match(script, /（古い順、新しいものは下）· 保存済みメッセージを60秒ごとに更新/);
  const html = read("index.html");
  for (const id of ["recentControls", "recentBoundary", "recentResults"]) assert.ok(html.includes(`id="${id}"`));
  assert.doesNotMatch(html, /投稿時刻順（読込済み）/);
});

test("mobile history guard plans panel entries, the root guard and popstate without touching the DOM", () => {
  const harness = accountHarness();
  const plan = (expression) => JSON.parse(harness.run(`JSON.stringify(${expression})`));
  const panel = (name) => ({ "slacklogger-view": "panel", panel: name });
  const root = { "slacklogger-view": "root" };
  // Opening a panel pushes one entry above the root guard; switching panels replaces that entry.
  assert.deepEqual(plan(`panelEntryPlan(null, "navigation")`), { method: "pushState", state: panel("navigation") });
  assert.deepEqual(plan(`panelEntryPlan(${JSON.stringify(root)}, "details")`), { method: "pushState", state: panel("details") });
  assert.deepEqual(plan(`panelEntryPlan(${JSON.stringify(panel("navigation"))}, "details")`), { method: "replaceState", state: panel("details") });
  assert.equal(plan(`panelEntryPlan(${JSON.stringify(panel("details"))}, "details")`), null, "An open panel is not pushed twice");
  // The root guard is armed once above the first entry and is never stacked twice.
  assert.deepEqual(plan(`rootGuardPlan(null)`), { method: "pushState", state: root });
  assert.equal(plan(`rootGuardPlan(${JSON.stringify(root)})`), null);
  assert.deepEqual(plan(`rootGuardPlan(${JSON.stringify(panel("account"))})`), { method: "replaceState", state: root });
  // Popstate: the reached entry decides the panel; leaving the root re-arms the guard, but only while signed in on a guarded device.
  assert.deepEqual(plan(`traversalPlan(null, true)`), { panel: null, rearm: true });
  assert.deepEqual(plan(`traversalPlan(${JSON.stringify(root)}, true)`), { panel: null, rearm: false }, "Back to the guard closes a panel without re-pushing");
  assert.deepEqual(plan(`traversalPlan(${JSON.stringify(panel("details"))}, true)`), { panel: "details", rearm: false });
  assert.deepEqual(plan(`traversalPlan(null, false)`), { panel: null, rearm: false }, "Login screen and desktop are not guarded");
  assert.deepEqual(plan(`traversalPlan({ "slacklogger-view": "panel", panel: "elsewhere" }, true)`), { panel: null, rearm: true }, "Unknown panel names are ignored");
  assert.deepEqual(plan(`traversalPlan("untrusted", true)`), { panel: null, rearm: true }, "Non-object history state never opens a panel");
});

test("history guard is wired to the archive, the account dialog and page unload only", () => {
  const script = read("app.js");
  assert.match(script, /window\.addEventListener\("popstate", onHistoryTraversal\);/);
  assert.match(script, /element\("sessionDialog"\)\.addEventListener\("close", \(\) => \{ if \(!leavingPage && historyPanel\(history\.state\) === "account"\) history\.back\(\); \}\);/);
  assert.match(script, /element\("archiveView"\)\.inert = false;\n  if \(guardActive\(\)\) applyHistoryPlan\(rootGuardPlan\(history\.state\)\);/);
  assert.match(script, /window\.addEventListener\("pagehide", \(\) => \{\n  leavingPage = true;/);
  assert.match(script, /window\.addEventListener\("pageshow", event => \{\n  leavingPage = false;/);
  assert.match(script, /const touchQuery = window\.matchMedia\("\(pointer: coarse\)"\);/);
  // The confirmation keeps the entry state (the root guard lives there), and the URL handling is unchanged.
  assert.match(script, /history\.replaceState\(history\.state, "", location\.pathname \+ location\.search\)/);
  assert.doesNotMatch(script, /history\.replaceState\(null/);
  assert.doesNotMatch(script, /location\.(?:hash|href)\s*=[^=]|history\.go\(/);
});

test("touch and narrow scroll regions opt out of horizontal overscroll navigation", () => {
  const css = read("style.css");
  assert.match(css, /html \{ background: var\(--shell\); overscroll-behavior-x: none; \}/);
  assert.match(css, /body \{[^}]*overscroll-behavior-x: none;/);
  assert.match(css, /\.app-grid \{ overscroll-behavior-x: none;/);
  assert.match(css, /\.message-list \{ overscroll-behavior-x: none;/);
  assert.match(css, /\.thread-section \{ overscroll-behavior-x: none;/);
  assert.match(css, /iOS Safari ignores\s+this CSS/);
});

test("reactions show standard emoji as Unicode, custom names as text, and who reacted in the title", () => {
  const h = presentationHarness();
  new vm.Script(read("emoji-data.js"), { filename: "emoji-data.js" }).runInContext(h.context);
  const lookup = h.context.window.SlackEmoji.lookup;
  assert.equal(lookup("+1"), "\u{1f44d}");
  assert.equal(lookup("thumbsup::skin-tone-3"), "\u{1f44d}\u{1f3fc}");
  assert.equal(lookup("point_up::skin-tone-2"), "\u261d\u{1f3fb}");
  for (const name of ["synthetic_custom", "constructor", "__proto__", "heart::skin-tone-2", "+1::skin-tone-9", ""]) assert.equal(lookup(name), null, name);
  const doc = fakeDocument();
  h.context.document.createElement = doc.createElement;
  h.context.fixtureState = { selectedWorkspaceId: WS, channels: [], threadParent: null, threadReplies: [], messages: [] };
  h.run("Object.assign(state, fixtureState); mergeUserNames({ user_names: { UREACTOR001: 'Synthetic One', UREACTOR002: 'Synthetic Two' } });");
  h.context.fixtureReactions = [
    { name: "+1", count: 2, users: ["UREACTOR001", "UREACTOR002"] },
    { name: "<img>", count: 4, users: ["UREACTOR002", "UREACTOR999"] },
    { name: "eyes", count: 1, users: ["UREACTOR999"] },
    { name: "broken", count: 0, users: [] }, null,
  ];
  const list = h.run("makeReactionList(fixtureReactions)");
  assert.deepEqual(list.children.map(chip => [chip.textContent, chip.title]), [
    ["\u{1f44d}2", "Synthetic One、Synthetic Two\n:+1:"],
    [":<img>:4", "Synthetic Two、ほか 3 人\n:<img>:"],
    ["\u{1f440}1", "名前未取得の 1 人\n:eyes:"],
  ]);
  assert.deepEqual(fakeTags(list).filter(tag => tag !== "ul" && tag !== "li" && tag !== "span"), []);
});

test("custom emoji become images or standard emoji in message text and reactions", () => {
  const h = presentationHarness();
  new vm.Script(read("emoji-data.js"), { filename: "emoji-data.js" }).runInContext(h.context);
  const doc = fakeDocument();
  Object.assign(h.context.document, { createElement: doc.createElement, createTextNode: doc.createTextNode });
  const image = "a1".repeat(32);
  h.context.fakeDoc = doc;
  h.context.fixtureEmoji = { images: { "合成_絵_文字": image, synthetic_pic: image, synthetic_bad: "../x", bow: image }, aliases: { "合成の同意": "+1", synthetic_nowhere: "no_such_emoji" } };
  h.run(`Object.assign(state, { selectedWorkspaceId: ${JSON.stringify(WS)}, channels: [], threadParent: null, threadReplies: [], messages: [] }); state.customEmoji = customEmojiResolver(fixtureEmoji, ${JSON.stringify(WS)});`);
  const render = text => { h.context.fixtureText = text; return h.run("window.SlackMessageRenderer.render(fakeDoc, fixtureText, presentationContext())"); };
  const flat = (node, out = []) => {
    if (node.tagName === "img") out.push(`[${node.alt}]`);
    else if (node.className === "message-emoji") out.push(`{${node.textContent}}`);
    else if (node.children.length) for (const child of node.children) flat(child, out);
    else out.push(node.textContent);
    return out;
  };
  const shown = text => flat(render(text)).join("");
  assert.equal(shown("時刻10:00:合成_絵_文字: :unknown:synthetic_pic::合成の同意:"), "時刻10:00[:合成_絵_文字:] :unknown[:synthetic_pic:]{\u{1f44d}}");
  // Italic and unknown-token syntax that overlaps a name must not split it.
  assert.equal(shown("(:合成_絵_文字: _ :synthetic_pic:"), "([:合成_絵_文字:] _ [:synthetic_pic:]");
  // Standard names win; unknown, unresolved and invalid entries stay as text.
  assert.equal(shown(":bow: :synthetic_nowhere: :synthetic_bad: :constructor:"), "{\u{1f647}} :synthetic_nowhere: :synthetic_bad: :constructor:");
  // Code is never replaced.
  assert.deepEqual(fakeTags(render("`:synthetic_pic:`\n```\n:synthetic_pic:\n```")).filter(tag => tag === "img"), []);
  const picture = render(":synthetic_pic:").children[0].children.find(node => node.tagName === "img");
  assert.equal(picture.src, `/api/v1/workspaces/${WS}/emoji/${image}`);
  assert.equal(picture.title, ":synthetic_pic:");
  const holder = picture.parent; picture.listeners.error();
  assert.equal(flat(holder).join(""), ":synthetic_pic:", "A missing image shows the name");
  h.context.fixtureReactions = [{ name: "合成_絵_文字", count: 2, users: [] }, { name: "合成の同意", count: 1, users: [] }, { name: "synthetic_nowhere", count: 1, users: [] }];
  const chips = h.run("makeReactionList(fixtureReactions)").children;
  assert.deepEqual(chips.map(chip => [chip.children[0].tagName, chip.children[0].className]), [["img", "custom-emoji"], ["span", "reaction-emoji"], ["span", "reaction-name"]]);
  assert.ok(!chips[0].children[0].title && !chips[1].children[0].title, "The chip keeps its own title");
  chips[0].children[0].listeners.error();
  assert.deepEqual([chips[0].children[0].className, chips[0].textContent], ["reaction-name", ":合成_絵_文字:2"]);
  // No image source other than the emoji route of this origin is accepted.
  for (const src of ["https://emoji.slack-edge.com/x.png", "//external.invalid/x", "/api/v1/me/avatar"]) {
    h.context.fixtureSource = src;
    assert.equal(h.run("window.SlackMessageRenderer.emojiNode(fakeDoc, { src: fixtureSource }, ':x:')"), null, src);
  }
});

test("mention periods are Japanese weeks and months, sent as exact UTC instants", () => {
  const harness = accountHarness();
  const run = (expression) => JSON.parse(harness.run(`JSON.stringify(${expression})`));
  const query = (range, now, from = "", to = "") => run(`(days => days && mentionQuery(days))(mentionDays(${JSON.stringify(range)}, ${JSON.stringify(from)}, ${JSON.stringify(to)}, Date.parse(${JSON.stringify(now)})))`);
  const period = (from, to) => ({ from, to });
  // Monday 2026-11-30 00:00 in Japan is still Sunday in UTC.
  const monday = "2026-11-29T15:00:00.000Z";
  assert.deepEqual(query("week", monday), period("2026-11-29T15:00:00.000000Z", "2026-12-06T15:00:00.000000Z"));
  assert.deepEqual(query("week", "2026-11-29T14:59:59.999Z"), period("2026-11-22T15:00:00.000000Z", "2026-11-29T15:00:00.000000Z"), "One millisecond earlier is the week before");
  assert.deepEqual(query("lastWeek", monday), period("2026-11-22T15:00:00.000000Z", "2026-11-29T15:00:00.000000Z"));
  assert.deepEqual(query("month", monday), period("2026-10-31T15:00:00.000000Z", "2026-11-30T15:00:00.000000Z"));
  assert.deepEqual(query("lastMonth", monday), period("2026-09-30T15:00:00.000000Z", "2026-10-31T15:00:00.000000Z"));
  // Across a year.
  assert.deepEqual(query("lastMonth", "2027-01-15T00:00:00Z"), period("2026-11-30T15:00:00.000000Z", "2026-12-31T15:00:00.000000Z"));
  assert.deepEqual(query("month", "2026-12-31T15:00:00Z"), period("2026-12-31T15:00:00.000000Z", "2027-01-31T15:00:00.000000Z"));
  // The chosen end date is included.
  assert.deepEqual(query("custom", monday, "2026-11-01", "2026-11-01"), period("2026-10-31T15:00:00.000000Z", "2026-11-01T15:00:00.000000Z"));
  for (const [from, to] of [["", "2026-11-01"], ["2026-11-02", "2026-11-01"], ["2020-01-01", "2026-11-01"], ["1999-12-31", "2000-01-02"], ["x", "y"]]) {
    assert.equal(query("custom", monday, from, to), null, `${from} ${to}`);
  }
  assert.deepEqual([null, 0, 59, 60, 3599, 3600, 3660, 86399, 86400, 90000].map((s) => harness.run(`replyTime(${s})`)),
    ["", "1分未満", "1分未満", "1分", "59分", "1時間", "1時間1分", "23時間59分", "1日", "1日1時間"]);
  assert.deepEqual([[0, 0], [3, 2], [8, 8]].map(([received, replied]) => harness.run(`replyRate({ received: ${received}, replied: ${replied} })`)), ["", "67%", "100%"]);
  // The count axis of the weekly chart: steps of 1, 2 or 5 times a power of ten, at most four above zero.
  assert.deepEqual([1, 4, 5, 8, 9, 20, 21, 53, 400, 401].map((most) => harness.run(`chartStep(${most})`)), [1, 1, 2, 2, 5, 5, 10, 20, 100, 200]);
  // The shown period: years only when a day is outside the current Japanese year.
  const label = (first, last, now) => harness.run(`periodLabel(dayNumber(${first}), dayNumber(${last}), Date.parse(${JSON.stringify(now)}))`);
  assert.equal(label("2026, 10, 24", "2026, 10, 30", "2026-11-30T03:00:00Z"), "11/24〜11/30");
  assert.equal(label("2025, 11, 29", "2026, 0, 4", "2026-01-02T00:00:00Z"), "2025/12/29〜2026/1/4");
  assert.equal(label("2025, 9, 1", "2025, 9, 31", "2026-11-30T03:00:00Z"), "2025/10/1〜2025/10/31");
  // 2026-12-31 15:00 UTC is already 2027 in Japan.
  assert.equal(label("2026, 11, 28", "2026, 11, 31", "2026-12-31T15:00:00Z"), "2026/12/28〜2026/12/31");
});

test("the mention statistics are offered only when the server says so", () => {
  const script = read("app.js");
  assert.match(script, /function canViewMentions\(\) \{ return state\.me\?\.mention_stats === true; \}/);
  assert.match(script, /function openMentions\(\) \{\n  if \(!canViewMentions\(\) \|\|/);
  // The button is hidden before the script runs and whenever the sign-in ends.
  assert.match(read("index.html"), /<button id="railMentions"[^>]* hidden>/);
  assert.match(script, /state\.me = null;[^\n]*element\("railMentions"\)\.hidden = true;/);
  // No list of people is part of the public screen.
  assert.doesNotMatch(script, /["'`][UW][A-Z0-9]{8,}["'`]/);
});

test("the tab icon before sign-in is the app's own image", () => {
  assert.match(read("index.html"), /<link id="tabIcon" rel="icon" href="\/favicon\.svg" type="image\/svg\+xml">/);
  // A plain drawing in the app's colour: no script, style, text or outside reference,
  // so no real workspace image is stored here.
  const icon = read("favicon.svg");
  assert.match(icon, /^<svg xmlns="http:\/\/www\.w3\.org\/2000\/svg" viewBox="0 0 64 64">/);
  assert.match(icon, /fill="#3f1042"/);
  assert.doesNotMatch(icon, /<(script|style|image|use|text|foreignObject)\b|href=|url\(|data:|\son\w+=/i);
  assert.ok(icon.length < 1024);
});
