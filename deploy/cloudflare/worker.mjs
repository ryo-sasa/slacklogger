// Public edge boundary: authentication and authorization belong to Rust.
export const PUBLIC_ORIGIN = 'https://slacklogger.team-logbook.workers.dev';
export const MAX_BODY = 16 * 1024;
export const STATIC_CSP = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; font-src 'self'; media-src 'none'; object-src 'none'; frame-src 'none'; worker-src 'none'; manifest-src 'none'; base-uri 'none'; form-action 'self' https://slack.com; frame-ancestors 'none'";
const STATIC_PATHS = new Set(['/', '/index.html', '/app.js', '/style.css', '/slack-mrkdwn.js', '/emoji-data.js', '/robots.txt', '/favicon.svg']);
const UUID = '[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}';
const workspace = `/api/v1/workspaces/${UUID}`;
const reads = [
  /^\/api\/v1\/me(?:\/avatar)?$/,
  new RegExp(`^${workspace}/(?:channels|status|icon)$`),
  // The web service answers 404 to anyone but the listed viewers.
  new RegExp(`^${workspace}/mentions(?:/[UW][A-Z0-9]{8,20})?$`),
  // Custom emoji names, and one stored image by the SHA-256 of its content.
  new RegExp(`^${workspace}/emoji(?:/[0-9a-f]{64})?$`),
  new RegExp(`^${workspace}/channels/${UUID}/messages$`),
  new RegExp(`^${workspace}/messages/${UUID}(?:/thread|/avatar)?$`),
  // Attachment bytes: the response body is passed through without buffering.
  new RegExp(`^${workspace}/files/${UUID}/content$`),
];
function methods(path) {
  if (reads.some(pattern => pattern.test(path))) return ['GET'];
  if (new RegExp(`^${workspace}/search$`).test(path)) return ['POST'];
  if (path === '/api/v1/me/ai-session') return ['POST'];
  if (/^\/auth\/slack\/(config|finish)$/.test(path)) return ['GET'];
  if (path === '/auth/slack/callback') return ['GET', 'POST'];
  if (/^\/auth\/slack\/(start|complete|logout)$/.test(path)) return ['POST'];
  return null;
}
function secure(response) {
  const headers = new Headers(response.headers);
  // getAll('Set-Cookie') is the Workers fallback; never split on commas (Expires).
  if (response.headers.has('set-cookie')) {
    const cookies = typeof response.headers.getSetCookie === 'function'
      ? response.headers.getSetCookie() : response.headers.getAll('Set-Cookie');
    headers.delete('set-cookie');
    for (const cookie of cookies) headers.append('Set-Cookie', cookie);
  }
  headers.set('Cache-Control', 'no-store');
  headers.set('X-Robots-Tag', 'noindex, nofollow');
  headers.set('X-Content-Type-Options', 'nosniff');
  headers.set('Referrer-Policy', 'no-referrer');
  // Never let the private service opt the browser into cross-origin access.
  for (const name of [...headers.keys()]) {
    if (name.startsWith('access-control-') || name === 'cdn-cache-control' || name === 'cloudflare-cdn-cache-control') headers.delete(name);
  }
  return new Response(response.body, { status: response.status, headers });
}
function error(status, text) {
  return secure(new Response(text, { status, headers: { 'Content-Type': 'text/plain; charset=utf-8' } }));
}
class BodyLimitError extends Error {}
async function boundedBody(request) {
  const length = request.headers.get('content-length');
  if (length !== null && !/^\d+$/.test(length)) throw new Error('invalid');
  if (length !== null && Number(length) > MAX_BODY) throw new BodyLimitError();
  if (!request.body) return undefined;
  const reader = request.body.getReader();
  const chunks = [];
  let size = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      size += value.byteLength;
      if (size > MAX_BODY) {
        try { await reader.cancel(); } catch { /* Cancellation cannot change a known limit failure. */ }
        throw new BodyLimitError();
      }
      chunks.push(value);
    }
  } finally { reader.releaseLock(); }
  const bytes = new Uint8Array(size);
  let offset = 0;
  for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.byteLength; }
  return bytes;
}
export default {
  async fetch(request, env) {
    try {
      const url = new URL(request.url);
      if (env.PUBLIC_ORIGIN !== PUBLIC_ORIGIN || url.origin !== PUBLIC_ORIGIN) return error(400, 'Invalid request.');
      if (url.href.length > 8192 || [...request.headers].reduce((n, [k, v]) => n + k.length + v.length, 0) > 16384) return error(413, 'Request too large.');
      const allowed = methods(url.pathname);
      const callback = url.pathname === '/auth/slack/callback';
      const queryCallback = callback && request.method === 'GET';
      // HEAD must never consume a login transaction, even with a callback query.
      if (callback && !allowed.includes(request.method)) return error(405, 'Method not allowed.');
      // Include a bare '?' (URL.search is empty for it). Never merge POST/query
      // inputs. Rust alone strictly parses GET code/state/error, including
      // unknown/duplicate keys and malformed escapes; preserve its input verbatim.
      const hasQuery = url.href.split('#', 1)[0].includes('?');
      if (url.pathname.startsWith('/auth/slack/') && hasQuery && !queryCallback) return error(400, 'Invalid request.');
      if (!allowed) {
        // Exact static allowlist; no SPA fallback for unknown API/admin paths.
        if (!STATIC_PATHS.has(url.pathname)) return error(404, 'Not found.');
        if (!['GET', 'HEAD'].includes(request.method)) return error(405, 'Method not allowed.');
        // html_handling=none serves literal filenames, including the welcome page.
        const assetPath = url.pathname === '/' ? '/index.html' : url.pathname;
        const asset = await env.ASSETS.fetch(new Request(`${PUBLIC_ORIGIN}${assetPath}`, { method: request.method }));
        const response = secure(asset);
        // Static-only policy: Rust /auth/slack/finish owns its inline completion hash.
        response.headers.set('Content-Security-Policy', STATIC_CSP);
        // Preserve Origin on native same-origin login POSTs. Cross-origin
        // navigation still sends no Referer; Origin:null is never accepted.
        if (url.pathname === '/' || url.pathname === '/index.html') response.headers.set('Referrer-Policy', 'same-origin');
        return response;
      }
      if (!allowed.includes(request.method)) return error(405, 'Method not allowed.');
      if (env.PRIVATE_PROXY_ENABLED !== 'true') return error(503, 'Private service disabled.');
      if (request.method === 'POST') {
        if (url.pathname === '/auth/slack/callback') {
          if (request.headers.get('content-type')?.split(';')[0].trim() !== 'application/x-www-form-urlencoded') return error(415, 'Unsupported content type.');
          // Cross-site form_post is intentional. Rust MUST bind and consume state/nonce.
        } else {
          const site = request.headers.get('sec-fetch-site');
          if (request.headers.get('origin') !== env.PUBLIC_ORIGIN || (site !== null && site !== 'same-origin')) return error(403, 'Request rejected.');
          if (url.pathname.endsWith('/search') && request.headers.get('content-type')?.split(';')[0].trim() !== 'application/json') return error(415, 'Unsupported content type.');
        }
      }
      // Config-only target, never derived from Host, query, forwarding or identity headers.
      const target = new URL(env.PRIVATE_ORIGIN);
      if (!['http:', 'https:'].includes(target.protocol) || target.username || target.password || target.pathname !== '/' || target.search || target.hash || target.hostname.endsWith('.invalid')) return error(503, 'Private service unavailable.');
      target.pathname = url.pathname;
      target.search = queryCallback && hasQuery ? (url.search || '?') : url.search;
      const headers = new Headers();
      const forwardedHeaders = ['accept', 'content-type', 'cookie', 'origin', 'sec-fetch-site'];
      // Preserve optional navigation restrictions for Rust's query callback.
      if (queryCallback) forwardedHeaders.push('sec-fetch-mode', 'sec-fetch-dest');
      for (const name of forwardedHeaders) {
        const value = request.headers.get(name);
        if (value !== null) headers.set(name, value);
      }
      // No Authorization, principal, CF identity, Host, forwarded headers or owner bearer.
      let body;
      try { body = await boundedBody(request); } catch (failure) {
        return failure instanceof BodyLimitError ? error(413, 'Request too large.') : error(400, 'Invalid request body.');
      }
      if (queryCallback) {
        if (body?.byteLength || Number(request.headers.get('content-length') ?? 0) > 0) return error(400, 'Invalid request body.');
        // Some runtimes can represent an empty GET stream; Fetch's Request
        // constructor still requires no body. No method or Origin is synthesized.
        body = undefined;
      }
      // Completion state and browser proof are HttpOnly cookies, never JSON/query.
      if (url.pathname.startsWith('/auth/slack/') && url.pathname !== '/auth/slack/callback' && body?.byteLength) return error(400, 'Invalid request body.');
      const upstream = await env.RUST_WEB.fetch(new Request(target, { method: request.method, headers, body, redirect: 'manual' }));
      if (upstream.status >= 400) {
        await upstream.body?.cancel();
        return error(upstream.status <= 599 ? upstream.status : 502, 'Private request failed.');
      }
      if (upstream.status >= 300 && upstream.status < 400) {
        const location = upstream.headers.get('location');
        if (!location) return error(502, 'Private service unavailable.');
        const redirect = new URL(location, PUBLIC_ORIGIN);
        const publicRedirect = redirect.origin === PUBLIC_ORIGIN && !redirect.search && ['/', '/auth/slack/finish'].includes(redirect.pathname);
        const slackRedirect = url.pathname === '/auth/slack/start' && redirect.origin === 'https://slack.com' && redirect.pathname === '/openid/connect/authorize';
        if (redirect.username || redirect.password || redirect.hash || (!publicRedirect && !slackRedirect)) {
          await upstream.body?.cancel();
          return error(502, 'Private service unavailable.');
        }
        // No upstream redirect body is needed; publish only a validated destination.
        await upstream.body?.cancel();
        const response = secure(new Response(null, { status: upstream.status, headers: upstream.headers }));
        response.headers.set('Location', redirect.href);
        response.headers.delete('Content-Length');
        return response;
      }
      return secure(upstream);
    } catch { return error(502, 'Private service unavailable.'); }
  },
};
