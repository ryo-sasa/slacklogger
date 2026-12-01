# Cloudflare 経由の公開

ブラウザから SlackLogger へ届く公開経路の正本。ログインと認可は [Slack ログイン](slack-login.md)、UI の配信手順は [Worker UI の更新](ops/worker-ui-deploy-runbook.md) を参照する。

## 要点

- 構成は workers.dev ＋ Workers Static Assets ＋ 小さな Worker ＋ Workers VPC Service ＋ Cloudflare Tunnel ＋ WSL 上の Rust Web（`slacklogger-web`）。独自ドメインは持たない。
- 公開 URL は `https://slacklogger.team-logbook.workers.dev`。Worker 名は `slacklogger`。
- 認証・認可はすべて Rust 側で行う。Worker は許可した経路だけを中継し、Cloudflare Access は使っていない。
- 未ログインで `/api/v1/me` は 401 を返す。

## 1. 経路

```text
ブラウザ
  → https://slacklogger.team-logbook.workers.dev
      ├─ 静的 UI（Static Assets）
      └─ Worker：許可した認証・API の経路だけを中継
          → Workers VPC Service（Web 入口の host/port だけ）
          → cloudflared（WSL の user unit `slacklogger-trial-tunnel`）
          → slacklogger-web（127.0.0.1:8086）
          → PostgreSQL
```

- DB、OpenBao、SSH、管理用 API は VPC Service の接続先にしない。
- 実装は `deploy/cloudflare/`（`worker.mjs`、`wrangler.static.toml`、`wrangler.example.toml`）。`wrangler.static.toml` の `PRIVATE_PROXY_ENABLED` の既定は false で、本番の配信では true にしている。

## 2. Worker が通す経路

静的配信は `/`、`/index.html`、`/app.js`、`/style.css`、`/slack-mrkdwn.js`、`/emoji-data.js`、`/robots.txt`、`/favicon.svg` の GET・HEAD だけ。`/` は Worker 内で `/index.html` に解決する。SPA fallback は無い。

Rust へ中継する経路：

| 経路 | Method |
|---|---|
| `/auth/slack/config` | GET |
| `/auth/slack/finish` | GET |
| `/auth/slack/start` | POST |
| `/auth/slack/complete` | POST（空 body） |
| `/auth/slack/callback` | GET（query）・POST（form_post） |
| `/auth/slack/logout` | POST |
| `/api/v1/me`、`/api/v1/me/avatar` | GET |
| `/api/v1/workspaces/{UUID}/{channels,status}` | GET |
| `/api/v1/workspaces/{UUID}/channels/{UUID}/messages` | GET |
| `/api/v1/me/ai-session` | POST（AI 用のログインの発行。Web の設定で有効にしたときだけ Rust 側に経路がある。2026-11-08 配布） |
| `/api/v1/workspaces/{UUID}/messages/{UUID}`、同 `/thread`、同 `/avatar` | GET |
| `/api/v1/workspaces/{UUID}/search` | POST |

本番の Worker は、添付本体、管理、health、未知の経路を公開しない。リポジトリの `worker.mjs` は添付本体の経路を含み、[添付の保存と配信の反映](ops/attachment-storage-runbook.md) の g で公開する。

## 3. Worker の制約

- 転送する request header は Accept、Content-Type、Cookie、Origin、Sec-Fetch-Site（callback の GET だけ Sec-Fetch-Mode・Sec-Fetch-Dest も）。Authorization、Host、forwarded 系、利用者を名乗る header は転送しない。
- start・complete・logout・検索の POST は、公開元と一致する Origin を必須にする。callback だけ cross-site の form_post と GET query を受ける（Rust 側で state・nonce を一回限りで検証する）。
- redirect は公開元の `/`・`/auth/slack/finish` と、start の Slack 認可先だけを許す。複数の Set-Cookie を個別に保持する。
- 入力の上限は URL 8,192 文字、header 合計 16,384 文字、body 16,384 bytes。超過は 413。
- 全応答に `Cache-Control: no-store` と noindex を付ける。上流の 4xx・5xx は固定のエラーに置き換える。request・body・Cookie は記録しない。
- Welcome の HTML だけ `Referrer-Policy: same-origin`（空 body の POST で Origin が `null` にならないようにする）。他は `no-referrer`。

## 4. 試験

```sh
node --test deploy/cloudflare/worker.test.mjs
```

Node 標準の test と mock だけを使う。Workers の実行、VPC・Tunnel、Rust・DB の確認の代わりにはならない。

`apps/slacklogger/examples/cloudflare_https_probe.rs` は、Worker → VPC Service → WSL のリスナーの通信だけを合成データで確かめる試験用の例。ログインや認可は確かめない。本番の構成には含まない。

## 5. 選定の理由と見直しの条件

- 2026-10-08 に、独自ドメインを買わず、利用者に VPN を入れさせず、既存のアプリと DB で試せる案として選んだ（比較は [Web 提供方式の比較](plan/SlackLogger_Access_Options_Comparison_20261008.md)）。
- Workers VPC はベータで、workers.dev は公式には個人・試作向け。常用を単純にするなら「独自ドメイン＋通常の Tunnel」が候補。見直しは未実施。
