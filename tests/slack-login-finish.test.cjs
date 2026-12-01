'use strict';
// Execute the exact Rust-served completion script in an isolated JS context.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const source = fs.readFileSync(path.join(__dirname, '../crates/archive-auth/src/web.rs'), 'utf8');
const literal = source.match(/const FINISH_SCRIPT: &str = ("(?:[^"\\]|\\.)*");/);
assert.ok(literal, 'completion script source missing');
const script = JSON.parse(literal[1]);

async function execute(response, reject = false) {
  const state = { status: '', navigated: [], calls: 0, cleared: false, timeout: null };
  const status = { set textContent(value) { state.status = value; } };
  const context = {
    AbortController,
    setTimeout(fn, ms) { assert.equal(ms, 15000); state.timeout = fn; return 7; },
    clearTimeout(id) { assert.equal(id, 7); state.cleared = true; },
    document: { getElementById(id) { assert.equal(id, 'status'); return status; } },
    location: { replace(value) { state.navigated.push(value); } },
    fetch: async (url, options) => {
      state.calls++;
      assert.equal(url, '/auth/slack/complete');
      assert.equal(options.method, 'POST');
      assert.equal(options.credentials, 'same-origin');
      assert.equal(options.cache, 'no-store');
      assert.equal(options.redirect, 'error');
      assert.equal(options.body, undefined);
      assert.ok(options.signal instanceof AbortSignal);
      if (reject) throw new Error('synthetic network failure');
      return { status: response };
    },
  };
  await vm.runInNewContext(script, context, { timeout: 1000 });
  assert.equal(state.calls, 1);
  assert.equal(state.cleared, true);
  return state;
}

test('only a completed session navigates to the fixed account confirmation path', async () => {
  assert.deepEqual((await execute(204)).navigated, ['/#account']);
});
test('unexpected success, denied and unavailable responses remain on the finish page', async () => {
  for (const status of [200, 302, 400, 401, 403, 500, 503]) {
    const result = await execute(status);
    assert.deepEqual(result.navigated, []);
    assert.match(result.status, /やり直/);
  }
});
test('network failure offers a retry without navigating or publishing secrets', async () => {
  const result = await execute(0, true);
  assert.deepEqual(result.navigated, []);
  assert.match(result.status, /接続/);
});
