"use strict";

// Dependency-free synthetic DOM contract; no server, browser or API required.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { test } = require("node:test");
const script = fs.readFileSync(path.join(__dirname, "..", "app.js"), "utf8");

function render(files) {
  const start = script.indexOf("function makeUnresolvedAttachmentList(");
  const end = script.indexOf("function makeMessageCard(", start);
  const document = { createElement(tag) {
    return { tag, children: [], textContent: "", append(...children) { this.children.push(...children); } };
  } };
  const context = vm.createContext({ document, files });
  return vm.runInContext(`${script.slice(start, end)}\nmakeUnresolvedAttachmentList(files)`, context);
}

test("unknown and malformed unresolved fields fail closed with fixed text only", () => {
  const hostile = '<img src="synthetic.invalid" onerror="throw 1">';
  const list = render([null, 1, {}, { name: null }, { name: hostile, reason: hostile, state: "ready", url: "synthetic.invalid", id: "synthetic-file" }, { name: "known.txt", reason: "deleted" }]);
  assert.equal(list.children.length, 6);
  for (const row of list.children) {
    assert.equal(row.tag, "li");
    assert.equal(row.children[0].children[0].textContent, "添付情報未解決");
    assert.equal(row.children[1].tag, "span");
    assert.equal(row.children.length, 2);
  }
  assert.equal(list.children[0].children[0].textContent, "名称不明");
  assert.equal(list.children[4].children[0].textContent, hostile);
  assert.equal(list.children[4].children[1].textContent, "理由不明");
  assert.equal(list.children[5].children[0].textContent, "known.txt");
  assert.equal(list.children[5].children[1].textContent, "削除済み");
});

test("extension is optional and never shares the complete attachment downloader", () => {
  assert.ok(script.includes("Array.isArray(message.unresolved_files) ? message.unresolved_files : []"));
  const renderer = script.slice(script.indexOf("function makeUnresolvedAttachmentList("), script.indexOf("function makeMessageCard("));
  for (const forbidden of ["fetch", "downloadAttachment", "slack_file_id", "metadata.id", "addEventListener", "createObjectURL", "href", "innerHTML"]) {
    assert.ok(!renderer.includes(forbidden));
  }
  assert.equal(render([]).children.length, 0);
});
