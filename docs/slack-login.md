# Slack ログインと閲覧の入口

利用者が Slack アカウントでログインし、参加しているチャンネルのログを閲覧する仕組みの正本。参加していないチャンネルの件数と名前を出す例外は [メンションの集計](mention-stats.md)。公開経路は [Cloudflare 経由の公開](cloudflare.md)、チャンネルごとの閲覧権限の同期は [参加情報の同期](slack-membership-sync.md) を参照する。

## 要点

- ワークスペースの有効な個人アカウントは、利用者登録 worker（directory）が自動で登録する。登録された人は誰でもログインできる。
- 閲覧できるのは「収集対象」かつ「本人が今参加している（参加情報が有効期限内）」チャンネルだけ。ログインしただけでは何も読めない。
- セッションは DB が正本。Cookie はその人専用の HttpOnly Cookie で、Bearer token は使わない。
- 公開 URL は `https://slacklogger.team-logbook.workers.dev/`。未ログインで `/api/v1/me` は 401 を返す。

## 1. 本番の構成（WSL の user unit）

| 用途 | unit | 備考 |
|---|---|---|
| Web・API | `slacklogger-trial-web-team` | `slacklogger-web`。`127.0.0.1:8086` で待ち受ける |
| 利用者登録 | `slacklogger-team-directory` | `slacklogger-directory`。周期 6 時間、有効期間 96 時間 |
| 参加情報の同期 | `slacklogger-team-membership` | `slacklogger-membership`。周期 48 時間、有効期間 72 時間 |
| 投稿者アイコン | `slacklogger-trial-avatars` | `slacklogger-avatars`（[アイコン](slack-avatar-cache.md)） |
| HTTPS 中継 | `slacklogger-trial-tunnel` | cloudflared。8086 へ中継 |

- unit 名の `trial`・`team` は導入時の名残で、機能の範囲を表さない。
- 各 worker は固定したバンドルの binary と、`/home/slackdev/.config/slacklogger/` 以下の 0600 の設定ファイルを使う。秘密値はリポジトリ外の private ファイルから読む。
- `deploy/linux/workspace/slacklogger-workspace-*@.service` は同じ 5 つの役割の unit 雛形だが、本番には導入していない。
- 旧経路の本人用 API（system `slacklogger-k22-api`、8082）と旧参加情報 writer（`slacklogger-k22-membership-refresh`）は使わない。旧 writer は新しい参加情報を上書きし得るので、再有効化しない。

## 2. ログインの流れ

1. `/` はアプリ名とログインボタンだけの小さなカード。HTML に実データを埋め込まない。
2. `/auth/slack/config` で入口を確認し、`/api/v1/me` で現在のセッションを確認する。
3. 未ログインなら空 body の form POST で `/auth/slack/start` へ進み、Slack の OpenID Connect（Sign in with Slack）へ移る。
4. Slack からの callback（form POST または GET query）で署名・nonce・state を一回限りで検証する。セッションはまだ発行しない。
5. 完了ページが、同じブラウザから一回限りの completion を POST する。元のブラウザと一致したときだけ DB にセッションを作り、Cookie を返す。
6. `/#account` で名前・ワークスペース・アイコンを確認し、「このアカウントで開く」で閲覧を始める。「別のアカウントでログイン」は、SlackLogger のセッションを失効させてから Slack のサインインページを案内する。
7. ログアウトはサーバーへ POST し、画面内の本文・検索語・利用者情報を消す。

- 認可要求の `team` には、設定したワークスペースを指定する（ワークスペース選択の補助で、本人確認の代わりではない）。`prompt=select_account` や `login_hint` は使わない。
- ログイン途中の状態は process 内に持つ。Web を再起動したら、ログインをやり直す。

## 3. 本人の対応付けとセッション

```text
OIDC で検証した (team_id, user_id)
  → workspaces.slack_team_id
  → slack_identity_links(workspace_id, slack_user_id)
  → 有効な principals.id
  → その人専用の sessions
```

- 同じ user ID でも team が違えば別人として扱う。メールアドレスや表示名でアカウントを統合しない。
- `sessions.token_digest` はセッション秘密文字列の SHA-256（生の 32 bytes）。ブラウザ用セッションは `slack_identity_link_id`・`browser_workspace_id`・`browser_generation` を必須にする（migration 0012）。既存の Bearer 用セッションとブラウザ用セッションは相互に受け付けない。
- ログイン許可は `browser_login_policies`（既定は無効）。世代を進めると旧セッションは失効し、再ログインが必要になる。
- セッションの期限は 1 秒〜24 時間（本番 3600 秒）、同じ identity の有効セッションは最大 32 件。
- AI 用のログイン（拡張セッション）: Web の設定 `ai_session`（`ttl_seconds` は 2〜90 日、`principals` は許可する principal の UUID）で有効にすると、`POST /api/v1/me/ai-session` が、ブラウザのログイン（期限 − 作成が 25 時間以内のセッション）から、同じ identity・ワークスペース・許可の世代を持つ期限の長い sessions の行を作り、秘密を 1 回だけ返す。毎回の確認はブラウザのセッションと同じ SQL。拡張セッションからは新しいものを作れない。取り消しは `/auth/slack/logout` と、既存の失効の trigger。DB の変更・権限の追加は無い。2026-11-08 配布。本番の設定は期限 90 日、許可は試作の利用者 1 人（[AI からの検索](ai-search-mcp.md)）。
- 発行と利用停止は同じ advisory lock で直列化し、停止直後に callback がセッションを復活させない。
- Web 用の DB role は、アーカイブ参照と、セッションの発行（7 列の INSERT）・失効（`revoked_at` の UPDATE）だけ。identity・membership・policy は書けない。

## 4. 利用者登録（directory）

- `auth.test` でワークスペースを確認し、`users.list` を全ページ取得する。途中で失敗したら、一部だけを全員の一覧として保存しない。
- bot、アプリ、停止済みアカウント、別 team は登録しない。新しいアカウントごとに principal と identity link を作る。
- 管理者が無効にしたアカウントやログイン許可を、定期同期で復活させない。
- 全員モード（Web 設定 version 2）では、セッションの発行時と利用時の両方で、有効期限内の登録を必須にする。

### 周期と有効期間

| 対象 | 周期 | 有効期間 |
|---|---|---|
| 利用者登録（directory） | 21,600 秒（6 時間） | 345,600 秒（96 時間） |
| 参加情報（チャンネルごと） | 172,800 秒（48 時間） | 259,200 秒（72 時間） |

- 参加情報の期限は `min(取得開始＋有効期間, directory の期限)`。directory が期限切れの間は、参加情報の新しい取得とログインも拒否する。
- 反映の遅れの目安：チャンネルからの退出は最大 48 時間＋約 20 分（取得失敗が続くと最後の成功から最大 72 時間）、ワークスペースの退会は最大 6 時間（directory 停止中は最大 96 時間）、新しい参加の表示は最悪で約 54 時間。
- 緊急に止めるとき：principal の無効化、`browser_login_policies.enabled=false`、`channel_grants` の失効、参加情報の `disable`、`collection_targets` の停止。
- 取得間隔と `Retry-After` は鮮度とは別の DB 台帳に保存し、再起動後も守る。取得失敗で有効期限を延ばさない。

### directory の設定（version 2）

```sh
slacklogger-directory --config /absolute/settings.json check|once|run
```

| 項目 | 内容 |
|---|---|
| `version` | `2`。version 1（単一 scope）と混在させない |
| `scope` | `workspace_id` と `team_id` だけ |
| `targets` | 各要素に `workspace_id`、`team_id`、`channel_id`（DB の UUID）、`channel_slack_id` |
| `method_minimum_intervals_ms` | 必須。8 要素（auth.test、conversations.list、conversations.info、conversations.members、conversations.history、conversations.replies、users.list、users.info の順） |
| `interval_seconds` | 60〜86,400 秒。本番 21,600 |
| `freshness_seconds` | 300〜604,800 秒。周期の 2 倍以上、かつ「参加情報の有効期間＋周期＋43,200 秒」以上 |
| `database_url_file`・`slack_token_file` | 所有者専用 private ファイルのパス |

`check` は設定の検査だけで、DB・Slack に接続しない。

## 5. Web 入口（slacklogger-web）

```sh
slacklogger-web --config /absolute/private/settings.json check
slacklogger-web --config /absolute/private/settings.json serve
```

| 項目 | 内容 |
|---|---|
| `version` | 個別許可は `1`、ワークスペース全員は `2`（本番は 2） |
| `public_origin` | 利用者が開く HTTPS の origin |
| `listen_port` | 待受ポート。host は 127.0.0.1 固定 |
| `database_url_file` | DB 接続設定ファイル（loopback か Unix socket だけ） |
| `cursor_key_file` | 32 bytes の鍵（小文字 hex 64 桁） |
| `slack_credentials_file` | Client ID・Client Secret の JSON（下記 §7） |
| `allowed_identities` | version 1 だけ。明示した team・user の組 |
| `allowed_team` | version 2 だけ。対象の team |
| `session_ttl_seconds` | 省略時 3600、1〜86400 |

- 設定と参照ファイルは、実行ユーザー所有・通常ファイル・0600・single-link を必須にする。symlink と相対パス、`PG*` 環境変数を拒否する。
- 起動時に migration・identity 登録・membership 更新は行わない。
- 応答はすべて no-store・noindex。管理用 health、添付本体の配信、任意パスの SPA fallback は持たない。
- Web UI は `apps/slacklogger/web-ui/` を binary に埋め込む。公開側は Cloudflare の Static Assets から同じファイルを配信する。

## 6. 閲覧画面

- 新しい投稿を下に表示する。スレッドと返信数を連動する。
- 本文中のメンションは、応答の `user_names`（Slack user ID → 表示名）と読込済みの投稿者名で解決する（[名前の解決](user-resolution.md)）。投稿者アイコンは DB に保存した画像を同一 origin から返す。
- 添付は、07PC に暗号化して保存した本体を、権限を確かめて配る（[添付](attachments.md) §6）。本体の無い添付は理由を表示する。
- 検索は文字列検索。意味検索の推論サービスは本番の Web に接続していない（[意味検索モデル](semantic-model.md)）。

### 3 か月前の境目

Slack 無料プランで閲覧できる直近約 90 日と、SlackLogger で読む古いログを分けて表示する。

- 境目は一覧 API がサーバー時刻で計算する「現在−90 日」（UTC）。応答の `cutoff` で返す。
- チャンネルを開くと、境目より前の新しい 50 件を古い順に表示する。末尾の「最近 3 か月のメッセージを表示」で境目以後を読み込む。
- 最近を表示したチャンネルだけ、約 60 秒ごとに保存済みメッセージを確認して追記する。これは DB の再読込みで、Slack からの取得時刻ではない。
- 一覧 API の指定：

| 指定 | 対象 | 並び |
|---|---|---|
| なし | 全期間 | 新しい順 |
| `window=older_than_90d` | 境目より前 | 新しい順（`cutoff` を含む） |
| `from=<cutoff>` | 境目以後 | 古い順 |

`window` と `from` は同時に指定できない。cursor は指定した窓に束縛する。

## 7. Slack アプリ側の設定

### Client ID・Client Secret の保存

```sh
node scripts/setup-slack-login.cjs          # 対話入力で保存（値は表示しない）
node scripts/setup-slack-login.cjs --check  # 形式・所有者・権限 0600 の確認
```

- 保存先は `~/.config/slacklogger/slack-oidc-client.json`（`version`、`client_id`、`client_secret`）。既存ファイルは上書きしない。
- 確認は形式の検査で、Slack 側で有効かどうかは確かめない。

### よくある表示

- `redirect_uri did not match any configured URIs`：Slack アプリの OAuth & Permissions → Redirect URLs に `https://slacklogger.team-logbook.workers.dev/auth/slack/callback` を追加して保存する。
- 同意画面のアプリ名が「bot」などになる：Basic Information → Display Information でアプリ名を変える。botユーザー名とは別の項目。
- 初回の同意画面をアプリ側の設定だけで省略する方法は確認できていない。

## 8. 試用管理 CLI（旧経路）

`slacklogger-trial-admin --config <file> check|inspect|apply|revoke` は、全員モード以前に 1 人・1 チャンネルを明示登録するための管理 CLI。全員モードの導入後は通常使わない。`revoke` はログイン許可と同期をまとめて失効させる。管理用接続は Web・membership と別の role を使う。

`apply` を使うには、`slacklogger_trial_manager` に `channel_kind_admitted` の EXECUTE と `private_channel_policies` の SELECT が要る。今の本番の権限では権限エラーになる。

## 9. 未確認・残課題

- ログインの同時利用負荷は未測定。
- Web を含む user unit の自動起動は linger と Windows 側の keepalive に依存する（[永続 unit と keepalive](ops/persistent-services-and-keepalive.md)）。
