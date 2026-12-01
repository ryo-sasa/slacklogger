#!/usr/bin/env node
'use strict';
// 用途: Wrangler（Cloudflare CLI）のログインを、利用者本人が承認して完了させる補助スクリプト（Mac側で利用者本人が実行する）。
// 使い方:
//   SL_EVIDENCE_DIR=<Git外の0700ディレクトリ> node scripts/ops/cloudflare-login.cjs
//   承認リンクを表示する場合（利用者本人が承認操作を行うためのURLだけを表示する）:
//   SL_EVIDENCE_DIR=... node scripts/ops/cloudflare-login.cjs --show-approval-link
// 環境変数:
//   SL_EVIDENCE_DIR  * 結果の証跡（0600）の保存先
//   SL_REPO_DIR        リポジトリのルート（既定: このファイルから2階層上）
// 注意:
//   - 認証の情報（承認コード、アクセストークン、PKCEの検証子）は保存も表示もしない。出力は受理結果のみ。
//   - 証跡には、結果の真偽値と終了コードだけを書く。生の出力は破棄する。
//   - 対象のデプロイは行わない（deployed は常に false）。
//   - 利用者がブラウザで承認する手続きであり、AIエージェントが承認を代行しない。
//   - Wrangler の設定（deploy/cloudflare/）は変更しない。
const fs = require('node:fs');
const path = require('node:path');
const { spawn } = require('node:child_process');

const evidence = process.env.SL_EVIDENCE_DIR;
if (!evidence) {
  console.error('SL_EVIDENCE_DIR を設定してください');
  process.exitCode = 2;
  return;
}
const repo = process.env.SL_REPO_DIR ? path.resolve(process.env.SL_REPO_DIR) : path.resolve(__dirname, '..', '..');
const env = { ...process.env, WRANGLER_SEND_METRICS: 'false', WRANGLER_WRITE_LOGS: 'false', WRANGLER_LOG_SANITIZE: 'true', CLOUDFLARE_AUTH_USE_KEYRING: 'true' };
// 既存の API トークン系の環境変数は、ブラウザ承認のログインに混ぜない
for (const key of Object.keys(env)) {
  if (/^(CLOUDFLARE_API_|CF_API_|CLOUDFLARE_ACCOUNT_ID|NODE_AUTH_TOKEN|NPM_TOKEN)/.test(key)) delete env[key];
}
// Wrangler はブラウザを自分で開く。OAuthのURL・state・コールバックのコードは
// メモリ内だけに置き、端末・証跡・デバッグログへ残さない。
// 要求する権限（scope）は必要に応じて見直す。
const scopes = ['account:read', 'user:read', 'workers_scripts:write', 'connectivity:admin'];
const args = ['deploy/cloudflare/node_modules/wrangler/bin/wrangler.js', 'login', '--use-keyring', '--scopes', ...scopes];
const showLink = process.argv[2] === '--show-approval-link';
if (showLink) args.push('--browser=false');

const child = spawn(process.execPath, args, { cwd: repo, env, stdio: ['ignore', 'pipe', 'pipe'], detached: true });
let output = '';
let error = '';
let expired = false;
let linkPrinted = false;
const stop = () => { try { process.kill(-child.pid, 'SIGTERM'); } catch {} };
const timer = setTimeout(() => { expired = true; stop(); }, 240000);

child.stdout.on('data', (data) => {
  output += data;
  if (output.length > 1048576) stop();
  if (showLink && !linkPrinted) {
    const candidates = output.replace(/\x1b\[[0-9;]*m/g, '').match(/https:\/\/dash\.cloudflare\.com\/[^\s<>"']+/g) || [];
    for (const value of candidates) {
      let url;
      try { url = new URL(value); } catch { continue; }
      if (url.origin !== 'https://dash.cloudflare.com' || url.pathname !== '/oauth2/auth' || !url.searchParams.has('code_challenge') || url.searchParams.has('access_token') || url.searchParams.has('code')) continue;
      // 利用者本人の同意を得るためのURL。パスワード・承認コード・アクセストークン・PKCE検証子ではない。
      // ただし、ノートや証跡へは保存しない。
      console.log(`APPROVAL_LINK=${url.href}`);
      linkPrinted = true;
      break;
    }
  }
});
child.stderr.on('data', (data) => { error += data; if (error.length > 1048576) stop(); });
process.once('SIGTERM', stop);
process.once('SIGINT', stop);

child.once('close', (code, signal) => {
  clearTimeout(timer);
  const receipt = {
    observedAt: new Date().toISOString(), code, signal, expired,
    loginReportedSuccess: code === 0 && /Successfully logged in/i.test(output),
    browserLaunchRequested: /Opening a link|Opening.*browser/i.test(output),
    authorizationDenied: /access_denied|access denied/i.test(output + error),
    authorizationTimedOut: /timed out|timeout|time out/i.test(output + error),
    callbackPortBusy: /EADDRINUSE/i.test(output + error),
    approvalLinkShown: linkPrinted,
    authorizationExpired: /expired|expiration/i.test(output + error),
    keychainRequired: true, rawOutputDiscarded: true, deployed: false,
  };
  fs.writeFileSync(path.join(evidence, `cloudflare-login-${Date.now()}.safe.json`), JSON.stringify(receipt, null, 2) + '\n', { flag: 'wx', mode: 0o600 });
  output = '';
  error = '';
  console.log(JSON.stringify(receipt));
  process.exitCode = code ?? 1;
});
