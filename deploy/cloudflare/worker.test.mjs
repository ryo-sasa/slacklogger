import test from 'node:test';
import assert from 'node:assert/strict';
import worker, { PUBLIC_ORIGIN, MAX_BODY, STATIC_CSP } from './worker.mjs';

const id = '00000000-0000-4000-8000-000000000001';
const search = `/api/v1/workspaces/${id}/search`;
const sameOriginPost = { method: 'POST', headers: { origin: PUBLIC_ORIGIN, 'sec-fetch-site': 'same-origin' } };
function fixture(overrides = {}) {
  const calls = [];
  const assets = [];
  const env = {
    PUBLIC_ORIGIN, PRIVATE_PROXY_ENABLED: 'true', PRIVATE_ORIGIN: 'http://rust-entry.test:8081',
    RUST_WEB: { async fetch(request) { calls.push(request); return new Response('{"synthetic":true}', { headers: { 'Cache-Control': 'public, max-age=999', 'Access-Control-Allow-Origin': '*' } }); } },
    ASSETS: { async fetch(request) { assets.push(request); return new Response('Synthetic placeholder'); } },
    ...overrides,
  };
  return { env, calls, assets, run: (path, options) => worker.fetch(new Request(PUBLIC_ORIGIN + path, options), env) };
}
test('disabled is default; assets do not imply API readiness', async () => {
  const f = fixture({ PRIVATE_PROXY_ENABLED: undefined });
  assert.equal((await f.run('/api/v1/me')).status, 503);
  assert.equal((await f.run('/auth/slack/start', sameOriginPost)).status, 503);
  assert.equal(f.calls.length, 0);
  assert.equal((await f.run('/')).status, 200);
  assert.equal(f.assets.length, 1);
});
test('explicit route and method allowlist; no files, admin, health, traversal or SPA fallback', async () => {
  const f = fixture();
  for (const path of ['/api/v1/admin', '/internal/health/live', '/v1/secret', '/postgres', '/unknown', `/api/v1/workspaces/${id}/files/${id}`, `/api/v1/workspaces/${id}/files/${id}/content/x`, `/api/v1/workspaces/${id}/files/x/content`, '/api/v1/me%2fadmin']) assert.equal((await f.run(path)).status, 404);
  assert.equal((await f.run('/api/v1/me', { method: 'POST' })).status, 405);
  assert.equal((await f.run('/auth/slack/logout')).status, 405);
  assert.equal((await f.run(search)).status, 405);
  assert.equal(f.calls.length, 0);
});
test('avatar bytes use the authenticated binding, never public assets or shared cache', async () => {
  const calls = [];
  const bytes = new Uint8Array([137, 80, 78, 71, 13, 10, 26, 10]);
  const f = fixture({ RUST_WEB: { async fetch(request) {
    calls.push(request);
    return new Response(bytes, { headers: {
      'content-type': 'image/png', 'cache-control': 'public, max-age=999',
      'cross-origin-resource-policy': 'same-origin',
    } });
  } } });
  const path = `/api/v1/workspaces/${id}/messages/${id}/avatar`;
  const response = await f.run(path, { headers: { cookie: 'synthetic=proof', authorization: 'Bearer never-forward' } });
  assert.equal(response.status, 200);
  assert.equal(response.headers.get('content-type'), 'image/png');
  assert.equal(response.headers.get('cache-control'), 'no-store');
  assert.equal(response.headers.get('cross-origin-resource-policy'), 'same-origin');
  assert.deepEqual(new Uint8Array(await response.arrayBuffer()), bytes);
  assert.equal(calls[0].headers.get('cookie'), 'synthetic=proof');
  assert.equal(calls[0].headers.get('authorization'), null);
  assert.equal(f.assets.length, 0);
  assert.equal((await f.run(path, { method: 'POST' })).status, 405);
  assert.equal((await f.run(path + '/other')).status, 404);
  const denied = fixture({ RUST_WEB: { async fetch() { return new Response('private', { status: 401 }); } } });
  await safeFailure(await denied.run(path), 401, 'Private request failed.');
});
test('fixed private origin and minimal headers; never forward bearer or asserted identity', async () => {
  const f = fixture();
  const response = await f.run('/api/v1/me?target=https://evil.test', { headers: {
    authorization: 'Bearer synthetic', 'x-user-id': 'synthetic', 'x-principal-id': 'synthetic',
    'x-forwarded-host': 'evil.test', forwarded: 'host=evil.test', host: 'evil.test',
    'cf-access-authenticated-user-email': 'synthetic@example.test', cookie: 'session=synthetic',
  } });
  assert.equal(response.status, 200);
  assert.equal(new URL(f.calls[0].url).origin, 'http://rust-entry.test:8081');
  assert.deepEqual([...f.calls[0].headers.keys()], ['cookie']);
  assert.equal(f.calls[0].headers.get('cookie'), 'session=synthetic');
  assert.equal(f.calls[0].redirect, 'manual');
  assert.equal(response.headers.get('cache-control'), 'no-store');
  assert.equal(response.headers.get('access-control-allow-origin'), null);
  assert.equal(response.headers.get('x-robots-tag'), 'noindex, nofollow');
});
test('own account portrait is a cookie-only private GET and cannot select another user', async () => {
  const f = fixture({ RUST_WEB: { async fetch(request) {
    f.calls.push(request);
    return new Response('synthetic portrait', { headers: { 'content-type': 'image/gif', 'cross-origin-resource-policy': 'same-origin' } });
  } } });
  const response = await f.run('/api/v1/me/avatar', { headers: {
    cookie: 'session=synthetic', authorization: 'Bearer must-not-forward', 'x-user-id': 'other',
  } });
  assert.equal(response.status, 200);
  assert.equal(response.headers.get('cache-control'), 'no-store');
  assert.equal(response.headers.get('content-type'), 'image/gif');
  assert.equal(response.headers.get('cross-origin-resource-policy'), 'same-origin');
  assert.equal(f.calls[0].url, 'http://rust-entry.test:8081/api/v1/me/avatar');
  assert.deepEqual([...f.calls[0].headers.keys()], ['cookie']);
  for (const method of ['POST', 'PUT', 'DELETE', 'HEAD', 'OPTIONS']) {
    assert.equal((await f.run('/api/v1/me/avatar', { method })).status, 405);
  }
  assert.equal((await f.run('/api/v1/me/avatar/other')).status, 404);
  assert.equal(f.calls.length, 1);
  assert.equal(f.assets.length, 0);
  const denied = fixture({ RUST_WEB: { async fetch() { return new Response('private', { status: 401 }); } } });
  await safeFailure(await denied.run('/api/v1/me/avatar'), 401, 'Private request failed.');
});
test('browser writes require exact Origin; POST callback still requires form_post', async () => {
  const f = fixture();
  for (const origin of [undefined, 'https://evil.test', 'null']) {
    const headers = { 'content-type': 'application/json' };
    if (origin) headers.origin = origin;
    assert.equal((await f.run(search, { method: 'POST', headers, body: '{}' })).status, 403);
  }
  assert.equal((await f.run(search, { method: 'POST', headers: { origin: PUBLIC_ORIGIN, 'content-type': 'application/json' }, body: '{}' })).status, 200);
  assert.equal((await f.run('/auth/slack/callback', { method: 'POST', headers: { origin: 'https://slack.com', 'content-type': 'application/x-www-form-urlencoded' }, body: 'state=synthetic&code=synthetic' })).status, 200);
  assert.equal((await f.run('/auth/slack/callback', { method: 'POST', body: '{}' })).status, 415);
});

async function safeFailure(response, status, message) {
  assert.equal(response.status, status);
  assert.equal(await response.text(), message);
  assert.equal(response.headers.get('set-cookie'), null);
  assert.equal(response.headers.get('location'), null);
  assert.equal(response.headers.get('cache-control'), 'no-store');
  assert.equal(response.headers.get('referrer-policy'), 'no-referrer');
  assert.equal(response.headers.get('x-robots-tag'), 'noindex, nofollow');
  assert.equal(response.headers.get('x-content-type-options'), 'nosniff');
}

test('GET callback preserves encoded query and method, without fabricating an Origin or browser proof', async () => {
  const query = `?code=synthetic%2b%2F%3d&state=${'a'.repeat(64)}`;
  const stateCookie = `__Host-slacklogger-login-state=${'a'.repeat(64)}; Secure; HttpOnly; Path=/; SameSite=Lax`;
  for (const origin of [undefined, 'https://slack.com']) {
    const calls = [];
    const f = fixture({ RUST_WEB: { async fetch(request) {
      calls.push(request);
      return new Response('synthetic upstream redirect body', {
        status: 303, headers: { location: '/auth/slack/finish', 'set-cookie': stateCookie },
      });
    } } });
    const headers = { 'sec-fetch-site': 'cross-site', 'sec-fetch-mode': 'navigate', 'sec-fetch-dest': 'document', authorization: 'Bearer synthetic-never-forward', 'x-user-id': 'synthetic-never-forward' };
    if (origin) headers.origin = origin;
    const response = await f.run('/auth/slack/callback' + query, { headers });
    assert.equal(response.status, 303);
    assert.equal(response.headers.get('location'), PUBLIC_ORIGIN + '/auth/slack/finish');
    assert.equal(await response.text(), '');
    assert.deepEqual(response.headers.getSetCookie(), [stateCookie]);
    assert.equal(response.headers.get('cache-control'), 'no-store');
    assert.equal(response.headers.get('referrer-policy'), 'no-referrer');
    assert.equal(response.headers.get('x-robots-tag'), 'noindex, nofollow');
    assert.equal(calls.length, 1);
    assert.equal(calls[0].url, 'http://rust-entry.test:8081/auth/slack/callback' + query);
    assert.equal(calls[0].method, 'GET');
    assert.equal(calls[0].body, null);
    assert.equal(calls[0].redirect, 'manual');
    assert.equal(calls[0].headers.get('origin'), origin ?? null);
    assert.equal(calls[0].headers.get('sec-fetch-site'), 'cross-site');
    assert.equal(calls[0].headers.get('sec-fetch-mode'), 'navigate');
    assert.equal(calls[0].headers.get('sec-fetch-dest'), 'document');
    assert.equal(calls[0].headers.get('cookie'), null);
    assert.equal(calls[0].headers.get('authorization'), null);
    assert.equal(calls[0].headers.get('x-user-id'), null);
  }
});

test('POST callback stays body-only; query and bare query marker are rejected without upstream calls', async () => {
  const f = fixture();
  const options = {
    method: 'POST', headers: { 'content-type': 'application/x-www-form-urlencoded', origin: 'https://slack.com' },
    body: `code=synthetic-code&state=${'a'.repeat(64)}`,
  };
  for (const query of ['?code=synthetic-private&state=synthetic-private', '?ancillary=synthetic-private', '?']) {
    await safeFailure(await f.run('/auth/slack/callback' + query, options), 400, 'Invalid request.');
  }
  assert.equal(f.calls.length, 0);
  assert.equal((await f.run('/auth/slack/callback', options)).status, 200);
  assert.equal(f.calls.length, 1);
  assert.equal(f.calls[0].method, 'POST');
  assert.equal(new URL(f.calls[0].url).search, '');
  assert.equal(await f.calls[0].text(), options.body);
});

test('HEAD callback always rejects before upstream, including queries; other methods stay closed', async () => {
  const f = fixture();
  for (const method of ['HEAD', 'PUT', 'DELETE', 'OPTIONS']) {
    for (const query of ['', '?', '?code=synthetic-private&state=synthetic-private']) {
      await safeFailure(await f.run('/auth/slack/callback' + query, { method }), 405, 'Method not allowed.');
    }
  }
  assert.equal(f.calls.length, 0);
});

test('GET callback exception does not allow queries on other auth routes', async () => {
  const f = fixture();
  for (const [path, options] of [
    ['/auth/slack/config', undefined], ['/auth/slack/finish', undefined],
    ['/auth/slack/start', sameOriginPost], ['/auth/slack/complete', sameOriginPost], ['/auth/slack/logout', sameOriginPost],
  ]) {
    for (const query of ['?state=synthetic-private', '?']) {
      await safeFailure(await f.run(path + query, options), 400, 'Invalid request.');
    }
  }
  assert.equal(f.calls.length, 0);
});

test('GET callback forwards raw validation input to Rust and never reflects its rejection or cookies', async () => {
  // These are transport assertions, not a substitute for Rust strict-parser tests.
  // In particular, do not URLSearchParams-normalize malformed/duplicate fields.
  const calls = [];
  const f = fixture({ RUST_WEB: { async fetch(request) {
    calls.push(request);
    return new Response('synthetic-private-provider-detail', {
      status: 400, headers: { 'set-cookie': 'synthetic-private=never-return', location: '/?synthetic-private' },
    });
  } } });
  for (const query of [
    '', '?', '?code=synthetic&state=synthetic', '?state=synthetic&error=synthetic-denied',
    '?state=synthetic&code=synthetic&code=other', '?state=synthetic&st%61te=other&code=synthetic',
    '?state=synthetic&code=synthetic&unknown=synthetic-private',
    '?state=synthetic&code=%', '?state=synthetic&code=%ff', '?state=synthetic&code=%00',
  ]) {
    await safeFailure(await f.run('/auth/slack/callback' + query), 400, 'Private request failed.');
    assert.equal(calls.at(-1).url, 'http://rust-entry.test:8081/auth/slack/callback' + query);
    assert.equal(calls.at(-1).method, 'GET');
  }
});

test('GET callback rejects declared or streamed nonempty bodies before forwarding', async () => {
  const f = fixture();
  const path = '/auth/slack/callback?code=synthetic&state=' + 'a'.repeat(64);
  for (const length of ['1', 'invalid']) {
    await safeFailure(await f.run(path, { headers: { 'content-length': length } }), 400, 'Invalid request body.');
  }
  await safeFailure(await f.run(path, { headers: { 'content-length': String(MAX_BODY + 1) } }), 413, 'Request too large.');
  // Node's Request constructor forbids GET bodies. Override only the body
  // accessor to exercise the ingress boundary for runtimes that expose one.
  for (const [size, status, message] of [[1, 400, 'Invalid request body.'], [MAX_BODY + 1, 413, 'Request too large.']]) {
    const request = new Request(PUBLIC_ORIGIN + path, { headers: { 'content-length': '0' } });
    Object.defineProperty(request, 'body', { value: new ReadableStream({ start(controller) {
      controller.enqueue(new Uint8Array(size)); controller.close();
    } }) });
    await safeFailure(await worker.fetch(request, f.env), status, message);
  }
  assert.equal(f.calls.length, 0);
  const empty = new Request(PUBLIC_ORIGIN + path);
  Object.defineProperty(empty, 'body', { value: new ReadableStream({ start(controller) { controller.close(); } }) });
  assert.equal((await worker.fetch(empty, f.env)).status, 200);
  assert.equal(f.calls.length, 1);
  assert.equal(f.calls[0].body, null);
});

test('GET callback retains proxy, URL and header admission limits', async () => {
  const f = fixture();
  await safeFailure(await f.run('/auth/slack/callback?code=' + 'x'.repeat(8192)), 413, 'Request too large.');
  await safeFailure(await f.run('/auth/slack/callback?code=synthetic', { headers: { 'x-synthetic': 'x'.repeat(16384) } }), 413, 'Request too large.');
  assert.equal(f.calls.length, 0);
  const disabled = fixture({ PRIVATE_PROXY_ENABLED: 'false' });
  await safeFailure(await disabled.run('/auth/slack/callback?code=synthetic&state=synthetic'), 503, 'Private service disabled.');
  assert.equal(disabled.calls.length, 0);
});
test('bounded bodies cover declared length and chunked streams', async () => {
  const f = fixture();
  const headers = { origin: PUBLIC_ORIGIN, 'content-type': 'application/json' };
  assert.equal((await f.run(search, { method: 'POST', headers: { ...headers, 'content-length': String(MAX_BODY + 1) }, body: '{}' })).status, 413);
  const body = new ReadableStream({ start(controller) { controller.enqueue(new Uint8Array(MAX_BODY)); controller.enqueue(new Uint8Array(1)); controller.close(); } });
  assert.equal((await f.run(search, { method: 'POST', headers, body, duplex: 'half' })).status, 413);
  assert.equal(f.calls.length, 0);
});
test('upstream failures and invalid configuration return only fixed errors', async () => {
  for (const upstream of [async () => { throw new Error('synthetic-secret'); }, async () => new Response('synthetic-secret', { status: 500 })]) {
    const f = fixture({ RUST_WEB: { fetch: upstream } });
    const response = await f.run('/api/v1/me');
    assert.ok(response.status >= 500);
    assert.ok(!(await response.text()).includes('synthetic-secret'));
    assert.equal(response.headers.get('cache-control'), 'no-store');
  }
  const f = fixture({ PRIVATE_ORIGIN: 'http://rust-web-entry.invalid:8080' });
  assert.equal((await f.run('/api/v1/me')).status, 503);
  assert.equal(f.calls.length, 0);
});
test('static routing drops query and cookies; rejects foreign public origin', async () => {
  const f = fixture();
  assert.equal((await f.run('/index.html?synthetic=1', { headers: { cookie: 'synthetic' } })).status, 200);
  assert.equal(f.assets[0].url, PUBLIC_ORIGIN + '/index.html');
  assert.equal(f.assets[0].headers.get('cookie'), null);
  assert.equal((await worker.fetch(new Request('https://evil.test/api/v1/me'), f.env)).status, 400);
});
test('root serves literal index.html when asset HTML handling is disabled', async () => {
  const assets = [];
  const f = fixture({ PRIVATE_PROXY_ENABLED: 'false', ASSETS: { async fetch(request) {
    assets.push(request);
    const found = new URL(request.url).pathname === '/index.html';
    return new Response(request.method === 'HEAD' ? null : found ? 'Synthetic welcome' : 'Not found', { status: found ? 200 : 404 });
  } } });
  for (const method of ['GET', 'HEAD']) {
    const response = await f.run('/?ignored=synthetic', { method, headers: { cookie: 'synthetic' } });
    assert.equal(response.status, 200);
    assert.equal(await response.text(), method === 'HEAD' ? '' : 'Synthetic welcome');
    assert.equal(assets.at(-1).url, PUBLIC_ORIGIN + '/index.html');
    assert.equal(assets.at(-1).method, method);
    assert.deepEqual([...assets.at(-1).headers], []);
  }
  assert.equal((await f.run('/unknown.html')).status, 404);
  assert.equal(assets.length, 2);
  assert.equal(f.calls.length, 0);
});
test('redirects cannot expose private target or arbitrary external hosts', async () => {
  for (const location of ['http://rust-entry.test:8081/internal', 'https://evil.test/', 'https://slack.com/not-oidc']) {
    const f = fixture({ RUST_WEB: { async fetch() { return new Response(null, { status: 302, headers: { location } }); } } });
    assert.equal((await f.run('/auth/slack/start', sameOriginPost)).status, 502);
  }
  const f = fixture({ RUST_WEB: { async fetch() { return new Response(null, { status: 302, headers: { location: 'https://slack.com/openid/connect/authorize?state=synthetic' } }); } } });
  assert.equal((await f.run('/auth/slack/start', sameOriginPost)).status, 302);
});
// Who may see the statistics is decided by the web service; the edge relays
// the two reads and passes its 404 on.
test('only the two mention statistics reads are relayed, with their query', async () => {
  const f = fixture();
  const query = '?from=2026-11-01T00%3A00%3A00.000000Z&to=2026-12-01T00%3A00%3A00.000000Z';
  const paths = [`/api/v1/workspaces/${id}/mentions`, `/api/v1/workspaces/${id}/mentions/USYNTHETIC01`, `/api/v1/workspaces/${id}/mentions/W00000001`];
  for (const path of paths) assert.equal((await f.run(path + query)).status, 200, path);
  assert.deepEqual(f.calls.map(call => new URL(call.url).search), [query, query, query]);
  for (const path of [
    `/api/v1/workspaces/${id}/mentions/`, `/api/v1/workspaces/${id}/mentions/usynthetic01`,
    `/api/v1/workspaces/${id}/mentions/CSYNTHETIC01`, `/api/v1/workspaces/${id}/mentions/U1234567`,
    `/api/v1/workspaces/${id}/mentions/USYNTHETIC01/other`, '/api/v1/workspaces/not-a-uuid/mentions',
    `/api/v1/workspaces/${id}/%6Dentions`, '/api/v1/mentions', `/api/v1/workspaces/${id}/mention`,
  ]) assert.equal((await f.run(path)).status, 404, path);
  for (const path of paths) assert.equal((await f.run(path, { method: 'POST', headers: { origin: PUBLIC_ORIGIN } })).status, 405, path);
  assert.equal(f.calls.length, 3);
  const refused = fixture({ RUST_WEB: { async fetch() { return new Response('{}', { status: 404 }); } } });
  for (const path of paths) assert.equal((await refused.run(path + query)).status, 404, path);
});
test('all supported read routes and auth interfaces reach only dedicated binding', async () => {
  const f = fixture();
  for (const path of [
    '/auth/slack/config', '/auth/slack/finish',
    `/api/v1/workspaces/${id}/channels`, `/api/v1/workspaces/${id}/status`, `/api/v1/workspaces/${id}/icon`,
    `/api/v1/workspaces/${id}/channels/${id}/messages`,
    `/api/v1/workspaces/${id}/messages/${id}`, `/api/v1/workspaces/${id}/messages/${id}/thread`,
  ]) assert.equal((await f.run(path)).status, 200);
  assert.equal((await f.run('/auth/slack/logout', { method: 'POST', headers: { origin: PUBLIC_ORIGIN } })).status, 200);
  assert.equal(f.calls.length, 9);
  for (const path of [`/api/v1/workspaces/${id}/icon/other`, '/api/v1/workspaces/not-a-uuid/icon', '/api/v1/icon']) assert.equal((await f.run(path)).status, 404);
  assert.equal((await f.run(`/api/v1/workspaces/${id}/icon`, { method: 'POST' })).status, 405);
  assert.equal(f.assets.length, 0);
});
test('custom emoji: only the list and a 64-digit image ID are read routes', async () => {
  const f = fixture();
  const emoji = `/api/v1/workspaces/${id}/emoji`, image = 'a1'.repeat(32);
  for (const path of [emoji, `${emoji}/${image}`]) assert.equal((await f.run(path)).status, 200);
  assert.equal(f.calls.length, 2);
  for (const path of [`${emoji}/`, `${emoji}/${image.slice(1)}`, `${emoji}/${image}a`, `${emoji}/${image.toUpperCase()}`, `${emoji}/${image}/other`, `${emoji}/index.json`]) {
    assert.equal((await f.run(path)).status, 404, path);
  }
  for (const path of [emoji, `${emoji}/${image}`]) assert.equal((await f.run(path, { method: 'POST' })).status, 405);
  assert.equal(f.calls.length, 2);
});
test('start and complete reject GET and CSRF; missing fetch-site requires exact Origin', async () => {
  for (const path of ['/auth/slack/start', '/auth/slack/complete']) {
    const f = fixture();
    assert.equal((await f.run(path)).status, 405);
    for (const origin of [undefined, 'null', 'https://evil.test', PUBLIC_ORIGIN + '/', 'https://sibling.team-logbook.workers.dev']) {
      const headers = { 'content-type': 'application/json', 'sec-fetch-site': 'same-origin' };
      if (origin !== undefined) headers.origin = origin;
      assert.equal((await f.run(path, { method: 'POST', headers, body: '{"state":"synthetic"}' })).status, 403);
    }
    for (const site of ['same-site', 'cross-site', 'none', 'invalid']) {
      assert.equal((await f.run(path, { method: 'POST', headers: { origin: PUBLIC_ORIGIN, 'sec-fetch-site': site, 'content-type': 'application/json' }, body: '{}' })).status, 403);
    }
    assert.equal(f.calls.length, 0);
    for (const site of [undefined, 'same-origin']) {
      const headers = { origin: PUBLIC_ORIGIN, 'content-type': 'application/json', cookie: '__Host-slack-browser=synthetic' };
      if (site) headers['sec-fetch-site'] = site;
      assert.equal((await f.run(path, { method: 'POST', headers })).status, 200);
    }
    assert.equal(f.calls.length, 2);
    assert.equal(await f.calls[0].text(), '');
    assert.equal(f.calls[0].headers.get('cookie'), '__Host-slack-browser=synthetic');
  }
});
test('complete uses only cookies; JSON proof and stream read errors are rejected', async () => {
  const f = fixture();
  assert.equal((await f.run('/auth/slack/complete', sameOriginPost)).status, 200);
  assert.equal(f.calls.length, 1);
  f.calls.length = 0;
  const headers = { origin: PUBLIC_ORIGIN, 'content-type': 'application/json' };
  assert.equal((await f.run('/auth/slack/complete', { method: 'POST', headers, body: '{"state":"synthetic"}' })).status, 400);
  assert.equal((await f.run('/auth/slack/complete?state=synthetic', { method: 'POST', headers })).status, 400);
  assert.equal((await f.run('/auth/slack/complete', { method: 'POST', headers, body: 'x'.repeat(MAX_BODY + 1) })).status, 413);
  const body = new ReadableStream({ start(controller) { controller.error(new Error('synthetic-secret')); } });
  const response = await f.run('/auth/slack/complete', { method: 'POST', headers, body, duplex: 'half' });
  assert.equal(response.status, 400);
  assert.equal(await response.text(), 'Invalid request body.');
  assert.equal(response.headers.get('cache-control'), 'no-store');
  assert.equal(f.calls.length, 0);
});
test('two __Host- cookies remain separate on JSON and callback redirects, including Expires commas', async () => {
  const cookies = [
    '__Host-slack-session=synthetic; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=3600',
    '__Host-slack-browser=; Path=/; Secure; HttpOnly; SameSite=None; Expires=Thu, 01 Jan 1970 00:00:00 GMT',
  ];
  for (const status of [200, 303]) {
    const f = fixture({ RUST_WEB: { async fetch() {
      const headers = new Headers({ 'Cache-Control': 'public', 'CDN-Cache-Control': 'max-age=3600', 'Cloudflare-CDN-Cache-Control': 'max-age=3600', Location: '/auth/slack/finish' });
      for (const cookie of cookies) headers.append('Set-Cookie', cookie);
      return new Response('synthetic response', { status, headers });
    } } });
    const response = await f.run('/auth/slack/callback', { method: 'POST', headers: { origin: 'https://slack.com', 'sec-fetch-site': 'cross-site', 'content-type': 'application/x-www-form-urlencoded' }, body: 'state=synthetic&code=synthetic' });
    assert.equal(response.status, status);
    assert.deepEqual(response.headers.getSetCookie(), cookies);
    assert.equal(response.headers.get('cache-control'), 'no-store');
    assert.equal(response.headers.get('cdn-cache-control'), null);
    assert.equal(response.headers.get('cloudflare-cdn-cache-control'), null);
    if (status === 303) {
      assert.equal(response.headers.get('location'), PUBLIC_ORIGIN + '/auth/slack/finish');
      assert.equal(await response.text(), '');
    }
  }
});
test('callback rejects Slack and non-fixed public redirects; finish stays gated', async () => {
  for (const location of ['https://slack.com/openid/connect/authorize', PUBLIC_ORIGIN + '/internal/health/live', PUBLIC_ORIGIN + '/auth/slack/finish#fragment', PUBLIC_ORIGIN + '/auth/slack/finish?state=synthetic']) {
    const f = fixture({ RUST_WEB: { async fetch() { return new Response('synthetic-secret', { status: 303, headers: { location } }); } } });
    const response = await f.run('/auth/slack/callback', { method: 'POST', headers: { 'content-type': 'application/x-www-form-urlencoded' }, body: 'state=synthetic' });
    assert.equal(response.status, 502);
    assert.equal(await response.text(), 'Private service unavailable.');
    assert.equal(response.headers.get('location'), null);
  }
  assert.equal((await fixture({ PRIVATE_PROXY_ENABLED: 'false' }).run('/auth/slack/finish')).status, 503);
  assert.equal((await fixture().run('/auth/slack/finish', sameOriginPost)).status, 405);
});
test('Workers getAll Set-Cookie fallback preserves separate cookies', async () => {
  const cookies = ['__Host-one=synthetic; Path=/; Secure; HttpOnly; SameSite=Lax', '__Host-two=synthetic; Path=/; Secure; HttpOnly; SameSite=None'];
  let fallbackCalls = 0;
  const f = fixture({ RUST_WEB: { async fetch() {
    const response = new Response('{}');
    for (const cookie of cookies) response.headers.append('Set-Cookie', cookie);
    response.headers.getSetCookie = undefined;
    response.headers.getAll = name => { assert.equal(name, 'Set-Cookie'); fallbackCalls++; return cookies; };
    return response;
  } } });
  const response = await f.run('/api/v1/me');
  assert.equal(response.status, 200);
  assert.deepEqual(response.headers.getSetCookie(), cookies);
  assert.equal(fallbackCalls, 1);
});
test('only fixed static assets are served with strict CSP while proxy is disabled', async () => {
  const f = fixture({ PRIVATE_PROXY_ENABLED: 'false' });
  for (const path of ['/', '/index.html', '/app.js', '/style.css', '/slack-mrkdwn.js', '/emoji-data.js', '/robots.txt', '/favicon.svg']) {
    for (const method of ['GET', 'HEAD']) {
      const response = await f.run(path + '?ignored=synthetic', { method, headers: { cookie: 'synthetic', authorization: 'Bearer synthetic' } });
      assert.equal(response.status, 200);
      assert.equal(response.headers.get('content-security-policy'), STATIC_CSP);
      assert.equal(response.headers.get('referrer-policy'), ['/', '/index.html'].includes(path) ? 'same-origin' : 'no-referrer');
      assert.equal(response.headers.get('cache-control'), 'no-store');
      assert.equal(response.headers.get('x-robots-tag'), 'noindex, nofollow');
      assert.equal(response.headers.get('x-content-type-options'), 'nosniff');
      assert.equal(f.assets.at(-1).url, PUBLIC_ORIGIN + (path === '/' ? '/index.html' : path));
      assert.equal(f.assets.at(-1).method, method);
      assert.deepEqual([...f.assets.at(-1).headers], []);
    }
    for (const method of ['POST', 'PUT', 'DELETE', 'OPTIONS']) assert.equal((await f.run(path, { method })).status, 405);
  }
  assert.match(STATIC_CSP, /form-action 'self' https:\/\/slack\.com;/);
  assert.match(STATIC_CSP, /script-src 'self'; style-src 'self';/);
  assert.doesNotMatch(STATIC_CSP, /unsafe-inline|unsafe-eval|data:|https:\/\/\*|\*/);
  assert.equal(f.assets.length, 16);
  assert.equal(f.calls.length, 0);
});
test('static aliases, private files and disabled proxy cannot bypass the allowlist', async () => {
  const f = fixture({ PRIVATE_PROXY_ENABLED: 'false' });
  for (const path of ['/tests/browser_ui_test.cjs', '/.assetsignore', '/.env', '/private/session.json', '/app.js.map', '/APP.js', '/app.js/', '/%61pp.js', '/%2eenv', '/assets/app.js', '/unknown.html', '//app.js', '/auth/slack/config.json', '/api/v1/me.js']) {
    assert.equal((await f.run(path)).status, 404);
  }
  for (const path of ['/api/v1/me', '/auth/slack/config', '/auth/slack/finish']) assert.equal((await f.run(path)).status, 503);
  assert.equal((await f.run('/auth/slack/start', sameOriginPost)).status, 503);
  assert.equal(f.assets.length, 0);
  assert.equal(f.calls.length, 0);
});
test('static CSP never replaces Rust finish completion hash policy', async () => {
  const csp = "default-src 'none'; script-src 'sha256-c3ludGhldGlj'; connect-src 'self'; frame-ancestors 'none'";
  const f = fixture({ RUST_WEB: { async fetch() { return new Response('synthetic completion', { headers: { 'Content-Security-Policy': csp } }); } } });
  const response = await f.run('/auth/slack/finish');
  assert.equal(response.status, 200);
  assert.equal(response.headers.get('content-security-policy'), csp);
  assert.equal(response.headers.get('referrer-policy'), 'no-referrer');
  assert.equal(response.headers.get('cache-control'), 'no-store');
});

test('extended session issuance is a same-origin POST only', async () => {
  const path = '/api/v1/me/ai-session';
  const f = fixture();
  assert.equal((await f.run(path)).status, 405);
  assert.equal((await f.run(path, { method: 'POST' })).status, 403);
  assert.equal((await f.run(path, { method: 'POST', headers: { origin: 'https://evil.example.test' } })).status, 403);
  assert.equal((await f.run(path, { method: 'POST', headers: { origin: PUBLIC_ORIGIN, 'sec-fetch-site': 'cross-site' } })).status, 403);
  assert.equal(f.calls.length, 0);
  const response = await f.run(path, sameOriginPost);
  assert.equal(response.status, 200);
  assert.equal(f.calls.length, 1);
  assert.equal(new URL(f.calls[0].url).pathname, path);
  assert.equal(f.calls[0].headers.get('authorization'), null);
  assert.equal(response.headers.get('cache-control'), 'no-store');
});

test('attachment content streams through the private binding with its delivery headers', async () => {
  const calls = [];
  const parts = [new Uint8Array(65536).fill(7), new Uint8Array([1, 2, 3])];
  let controller;
  const f = fixture({ RUST_WEB: { async fetch(request) {
    calls.push(request);
    return new Response(new ReadableStream({ start(value) { controller = value; value.enqueue(parts[0]); } }), { headers: {
      'content-type': 'application/octet-stream', 'content-length': String(65539),
      'content-disposition': "attachment; filename=\"__.bin\"; filename*=UTF-8''%E5%90%88.bin",
      'content-security-policy': "default-src 'none'; sandbox", 'cross-origin-resource-policy': 'same-origin',
      'cache-control': 'public, max-age=999',
    } });
  } } });
  const path = `/api/v1/workspaces/${id}/files/${id}/content`;
  const response = await f.run(path, { headers: { cookie: 'synthetic=proof', 'sec-fetch-site': 'same-origin', authorization: 'Bearer never-forward', range: 'bytes=0-1' } });
  assert.equal(response.status, 200);
  for (const [name, value] of [
    ['content-type', 'application/octet-stream'], ['content-length', '65539'], ['cache-control', 'no-store'],
    ['content-disposition', "attachment; filename=\"__.bin\"; filename*=UTF-8''%E5%90%88.bin"],
    ['content-security-policy', "default-src 'none'; sandbox"], ['cross-origin-resource-policy', 'same-origin'],
    ['x-content-type-options', 'nosniff'],
  ]) assert.equal(response.headers.get(name), value, name);
  // The response starts before the upstream body is complete.
  const reader = response.body.getReader();
  assert.equal((await reader.read()).value.byteLength, 65536);
  controller.enqueue(parts[1]);
  controller.close();
  assert.deepEqual((await reader.read()).value, parts[1]);
  assert.equal((await reader.read()).done, true);
  assert.deepEqual([...calls[0].headers.keys()].sort(), ['cookie', 'sec-fetch-site']);
  for (const method of ['HEAD', 'POST', 'PUT', 'DELETE', 'OPTIONS']) assert.equal((await f.run(path, { method })).status, 405);
  assert.equal(calls.length, 1);
  assert.equal(f.assets.length, 0);
});

test('an attachment cut off upstream fails the download; upstream refusals stay generic', async () => {
  const path = `/api/v1/workspaces/${id}/files/${id}/content`;
  const cut = fixture({ RUST_WEB: { async fetch() {
    return new Response(new ReadableStream({ start(controller) { controller.enqueue(new Uint8Array(4)); controller.error(new Error('synthetic-secret')); } }), { headers: { 'content-length': '8' } });
  } } });
  const response = await cut.run(path);
  assert.equal(response.status, 200);
  await assert.rejects(response.arrayBuffer());
  for (const status of [401, 403, 404, 503]) {
    const refused = fixture({ RUST_WEB: { async fetch() { return new Response('{"error":"synthetic-private"}', { status, headers: { 'content-disposition': 'inline' } }); } } });
    const result = await refused.run(path);
    assert.equal(result.headers.get('content-disposition'), null);
    await safeFailure(result, status, 'Private request failed.');
  }
});
