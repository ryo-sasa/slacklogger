# ログイン画面と投稿者アイコンの保存・配信

## 実装と確認状況

ログイン画面を中央の小さなカードに整理し、投稿者アイコンをサーバーのDBへ保存して認証付きURLから配信する実装を追加した。

2026-10-09、固定154-file source `bd26522248ab86cac9e5e017665554b52cb999953c448d70c02bf32f19750bba`で正式WSL検証に成功した。

- PostgreSQL 17／pg_tde／OpenBaoの隔離した合成DB：ブラウザ認証・membership・試用管理の3試験が各1 pass、skipなし。画像保存・再読出し・別ユーザー拒否・権限失効・ログアウト拒否も確認した。
- 非DBの既存関連契約57 registrations、画像形式／取得URLの単体8件が成功。形式検査・変更対象のClippy診断は0。
- Mac：合成ブラウザ14件、静的契約4件、Worker26件が成功。デスクトップ・モバイルの画像を開いて表示確認した。
- 初回DB試験ではテスト内の権限復元手順を修正。続く単体試験では転送対象に不足していた既存テスト補助ファイルを追加し、最終固定版で全対象を通した。

本番では user unit `slacklogger-trial-avatars` が動いている（[Slack ログイン](slack-login.md)）。設定 version 3（全収集チャンネルを対象にする）の本番適用の有無は要確認（[名前の解決](user-resolution.md)）。

## ログイン画面

- 左側の機能説明とフッターを削除。カードにはアプリ名、Slackログインボタン、現在の状態と必要時の再試行操作を表示する。
- `welcomeHeading` と `tabindex="-1"` を維持し、ログアウト時などのフォーカス移動先に使う。
- `loginForm` は空のネイティブ `POST /auth/slack/start`。Cookieによるログイン状態の確認とログアウト処理を維持する。
- 画面幅に合わせてカードを中央配置し、キーボード操作と状態通知を維持する。

## 保存先と画像の検査

`migrations/0014_avatar_cache.sql` は既存の `public.slack_users` に次の3列を追加する。

| 列 | 型 | 内容 |
|---|---|---|
| `avatar_content_type` | `text` | 検査済みMIME |
| `avatar_bytes` | `bytea` | 画像本体 |
| `avatar_fetched_at` | `timestamptz` | 保存成功時刻 |

キャッシュはワークスペースとSlack利用者の組に対応する。新しい画像テーブル、画像ファイル、暗号鍵を作らず、既存のTDE対象テーブルに保持する。プロセス再起動後もDBに残る。

許可するMIMEは `image/png`、`image/jpeg`、`image/gif`、`image/webp` の4種類。画像は1〜262,144バイト（256 KiB）、ヘッダー上の幅・高さはそれぞれ1〜4096ピクセル。保存・読出しの両方でMIMEと形式のシグネチャ、構造・終端等、寸法を検査する。サーバー検査は画素の完全なデコードではなく、ブラウザでデコードできない場合も文字の代替表示になる。SVG・HTMLは受け付けない。

DB制約は3列すべてNULL、または3列すべて非NULLで許可MIME・バイト数内であることを要求する。更新は既存利用者の3列だけを対象とし、利用者の新規作成や表示名の変更は行わない。

更新失敗時には既存画像と保存成功時刻を変更しない。24時間は更新候補になる基準であり、画像の削除期限ではない。取得先の障害中も、最後に保存できた画像を現在の閲覧権限に基づいて配信する。

## 取得・更新処理

独立した `slacklogger-avatars` が、設定で指定した対象を周期的に処理する。設定の形式は次の2種類（移行手順は [user-resolution.md](user-resolution.md) の「アイコン取得（設定 version 3）」）。

- version 3（現行）: 設定したワークスペースの収集中チャンネル（`collected`・`enabled`）すべてで、閲覧可能な投稿（`state='visible'`・削除トゥームストーン無し）がある投稿者。
- version 1/2（旧）: 設定の `channel_id` 1チャンネルの投稿者だけ。ロールバック用に残す。

1. 有効なワークスペース・収集対象・チャンネルに属する、削除されていない表示可能メッセージの投稿者を選ぶ。既存の `slack_users` 行が必要で、本文や表示名は取得しない。
2. 画像未保存、または保存から24時間を超えた利用者を選ぶ。version 3 は未保存を先に、その中で最近投稿した利用者から順に `max_candidates_per_cycle`（1〜200）人まで。削除済み・bot・画像取得の再試行待ち（`avatar_retry_after` が未来）の利用者は選ばない。version 1/2 は未保存・古い順に最大200人。
3. 候補がある場合、最初の取得前に `auth.test` でトークンのチームと設定の `team_id` の一致を確認する。
4. `users.info` で要求した利用者IDと応答IDを照合し、`image_72`、`image_48`、`image_192`、`image_32` の順に許可URLを選ぶ。対象IDは `U` または `W` で始まるSlack利用者ID。
5. 画像を検査し、保存直前に現在の収集対象・メッセージ状態・投稿者を再確認して3列を更新する。

`run` は各処理周期の終了後、通常15分待機する。`users.info` の要求開始間隔は最低6秒で、初回にも待機を設ける。Slack API応答は128 KiB、画像は256 KiBに制限する。接続タイムアウトは5秒、HTTP要求は15秒、画像取得全体は25秒。

HTTP 429ではその周期を中断し、`Retry-After` を尊重する。次の周期までの待機は15分と指定待機時間の長い方。指定なしは60秒、指定秒数の下限は6秒で、不正・表現範囲外の指定を短い既定値へ置き換えず処理を停止する。`once` は429の待機中も排他ロックを保持し、再取得せず失敗で終了する。初回 `auth.test` の429も指定時間待機後に終了する。

共有予算による短い延期は、周期内で待ってから同じ利用者を再試行する。`users.info` の最小間隔に達していない場合、要求を送る前に延期が返る（HTTPは送らない）。定数は次のとおり。

- 延期が10秒以下（`INLINE_DEFER_MAX`）の場合だけ待つ。待ち時間は延期時間に50ms（`INLINE_DEFER_MARGIN`）を加える。
- 同一利用者の待機は最大2回（`INLINE_DEFER_ATTEMPTS`）。3回目の延期、または10秒を超える延期は、従来どおり周期を中断する（`rate_limited` を加算し、次の周期までは `max(15分, 指定待機時間)` 待つ）。
- 1周期の待機合計は600秒まで（`INLINE_DEFER_CYCLE_TOTAL`）。超える場合も周期を中断する。
- 待機回数は `avatar_cycle` 行の `deferred_waits` に出す（数値のみ）。待機は `rate_limited` に数えない。
- 実際のHTTP 429（Slackの `Retry-After`）と初回 `auth.test` の扱いは変えない。429を受けた後は、同じ周期内で再試行しない。

同じ対象の重複実行はDBのセッション単位advisory lockで拒否する。version 3 はワークスペース単位（`slacklogger.avatars.v3:<ワークスペースUUID>`）、version 1/2 はワークスペース・チャンネル単位の従来の鍵。version 1/2 と version 3 は互いに排他しないため、同じワークスペースで同時に動かさない。ロック接続を監視し、切断時は処理を終了する。保存時には既存のチャンネル更新・権限変更と共通のトランザクションロックを取得し、READ COMMITTEDで対象を再検査する。

### version 3 の失敗時の扱い

- 画像なし・取得先の応答IDの不一致・画像の検査失敗: 保存せず、その利用者の `avatar_retry_after` を24時間後に設定する。
- 一時的な接続・応答の失敗: 保存せず、`avatar_retry_after` を1時間後に設定する。
- HTTP 429: 保存せず周期を中断し、Slackの `Retry-After` を待つ。利用者単位の再試行抑止は設定しない。
- 取得と保存に成功: `avatar_retry_after` を NULL に戻す。
- version 1/2 では `avatar_retry_after` を設定しない（候補の選び方は従来どおり）。

### 外部画像の取得範囲

Slack APIと画像取得には別のHTTPクライアントを使用する。画像要求にはBotトークンやCookieを付けず、環境プロキシと自動リダイレクトを使用しない。

取得先はHTTPSの許可ホスト・パス・クエリに限定する。Slackのアバター配信先、限定されたSlack静的画像、Gravatarのアバターパス、これらを参照する `i0.wp.com`〜`i2.wp.com` が対象。任意の外部URLを受け付ける画像プロキシにはしない。IPアドレス、userinfo、443以外のポート、フラグメント、パスの正規化を利用する指定を拒否する。リダイレクトは最大2回で、遷移先も毎回同じ規則で検査する。

## API・Worker・ブラウザ

```text
GET /api/v1/workspaces/{workspace_uuid}/messages/{message_uuid}/avatar
```

- ブラウザのHttpOnly Cookieセッションとワークスペース範囲が必要。クエリは受け付けない。
- 対象メッセージの現在の閲覧権限を確認して投稿者を決定し、キャッシュ読出し後にもメッセージ・権限・投稿者・チャンネルを確認する。セッションは応答生成後にも再確認する。
- 成功時は検査済み画像のMIMEとバイト列を返す。画像未保存、対象不存在、閲覧不可は404。未認証は401、DB等の障害はエラー応答となる。
- `Cache-Control: no-store`、`X-Content-Type-Options: nosniff`、`Cross-Origin-Resource-Policy: same-origin` を適用する。永続保存先はDBであり、ブラウザやCDNへの画像保存を目的にしない。
- Cloudflare WorkerはこのGET経路を固定許可リストに追加し、CookieをRustへ中継する。外部公開側からのAuthorization・利用者識別ヘッダーを転送せず、認証・認可はRust側で行う。静的画面のCSPは `img-src 'self'` を維持する。

フロントエンドは認証済み画面で、選択中ワークスペースと一致する小文字ハイフン区切りUUIDから上記パスを組み立てる。API応答内の外部画像URLは使わない。Webプロセス・Worker・ブラウザへアバター取得用Botトークンを渡さず、閲覧時の画像要求からSlack APIを呼ばない。

一覧は遅延読込み、スレッドは即時読込み。固定サイズ・`object-fit: cover` とし、画像読込み完了までは名前の先頭文字を表示する。失敗時は画像要素を除去し、同じ要素で再試行を繰り返さない。画像やBlobをブラウザストレージへ保存せず、セッション消去時は画像を含むメッセージ要素を取り除く。

### ログイン本人のアイコン

アカウント確認画面とログイン状態の画面には、`GET /api/v1/me/avatar`を使う。対象はCookieセッションに結び付いた検証済みSlack利用者だけで、user ID・team ID・画像URLの指定は受け付けない。画像の保存先・形式検査・no-store・返却前のセッション再確認は投稿者画像と共通。

ここでは本人の情報を返すため、表示するメッセージの指定は不要。メッセージ側の画像は引き続きそのメッセージの閲覧権限を必要とする。画像取得処理の対象は既存の収集範囲の投稿者のままであり、本人画像が未保存の場合は頭文字を使う。閲覧用WebプロセスからSlackへ画像を取りに行く処理は追加しない。実装・検証・配信状況は[Web入口のアカウント確認](slack-login.md)を参照。

## CLIと設定

以下は架空のID・パスによる設定例。DB接続文字列とSlackトークンはJSONへ埋め込まず、個別の保護ファイルを参照する。

```json
{
  "version": 1,
  "database_url_file": "/srv/slacklogger-example/private/avatar-database-url",
  "slack_token_file": "/srv/slacklogger-example/private/slack-token",
  "workspace_id": "00000000-0000-4000-8000-000000000001",
  "channel_id": "00000000-0000-4000-8000-000000000011",
  "team_id": "TSYNTHETIC001"
}
```

未知のJSONキー、version不一致、nil UUID、不正なSlackチームIDを拒否する。

version 3 の形式（ワークスペース全体。`channel_id` は書かない。値は形式の説明用の例で、運用値ではない）:

```json
{
  "version": 3,
  "database_url_file": "/srv/slacklogger-example/private/avatar-database-url",
  "slack_token_file": "/srv/slacklogger-example/private/slack-token",
  "workspace_id": "00000000-0000-4000-8000-000000000001",
  "team_id": "TSYNTHETIC001",
  "max_candidates_per_cycle": 60,
  "method_minimum_intervals_ms": [1000, 1000, 1000, 1000, 1000, 1000, 1000, 3000]
}
```

- `max_candidates_per_cycle`: 1周期に処理する上限人数（1〜200）。version 3 では必須。
- `method_minimum_intervals_ms`: Slackメソッドごとの最小間隔（ミリ秒、正の整数8個）。順序は `auth.test`、`conversations.list`、`conversations.info`、`conversations.members`、`conversations.history`、`conversations.replies`、`users.list`、`users.info`。version 3 では必須で、省略（legacy_unbudgeted）は拒否する。
- version 1/2 の設定と version 3 の設定は、キーの組み合わせで区別する。version 1/2 に `max_candidates_per_cycle` を書くと拒否する。version 3 に `channel_id` を書くと拒否する。設定ファイルと参照ファイルは正規化済み絶対パス、実行利用者所有、通常ファイル、mode 0600、リンク数1が必要。祖先を含むシンボリックリンクをたどらず、読出し中の差し替えも検査する。サイズ上限は設定128 KiB、DB接続ファイル8192バイト、トークンファイル4097バイト。トークンは任意の末尾LFを1つ除いた後、1〜4096バイトのASCII表示可能文字に限定する。

DB接続先は明示ポート付きのループバックIPまたはUnix socket絶対パスに限定する。接続文字列のクエリ・フラグメントを受け付けず、`PG` で始まる環境変数を拒否し、既定のpassfileを読まない。

```text
slacklogger-avatars --config /srv/slacklogger-example/private/avatars.json check
slacklogger-avatars --config /srv/slacklogger-example/private/avatars.json once
slacklogger-avatars --config /srv/slacklogger-example/private/avatars.json run
```

| コマンド | 動作 |
|---|---|
| `check` | ローカルの設定・参照ファイルだけを検査。DB接続、HTTPクライアント、リスナーを作らず、成功時は `avatar_check_ok` |
| `once` | 実行環境・権限を検査し、最大200候補の1周期を処理。失敗・429があれば終了失敗 |
| `run` | 実行環境・権限を各周期で検査し、更新を繰り返す。SIGINT/SIGTERMで終了 |

ログは候補・保存・スキップ・失敗・429の件数、周期の上限（`limit`）と経過秒（`elapsed_s`）、短い予算待ちの回数（`deferred_waits`）、固定エラーコードのみ。トークン、接続文字列、利用者ID、画像URL、本文、外部サービスの生エラーを出力しない。

## DB権限とTDEの実行条件

migration 14と専用ロールの権限は事前に管理側で用意する。更新プロセスはmigration、CREATE、GRANTを実行しない。Web用ロールと画像更新用ロールを分ける。

画像更新用ロールには `public` のUSAGEと、次の**列単位SELECT**を付与する。テーブル全体のSELECTでは、不要な列への権限も有効になるため実行時検査に合格しない。

| テーブル | SELECT対象列 |
|---|---|
| `workspaces` | `id`, `slack_team_id`, `state` |
| `channels` | `workspace_id`, `id`, `slack_channel_id`, `collected`, `kind` |
| `collection_targets` | `workspace_id`, `channel_id`, `enabled` |
| `slack_users` | `workspace_id`, `slack_user_id`, `avatar_bytes`, `avatar_fetched_at`, `deleted`, `bot_id`, `avatar_retry_after` |
| `messages` | `workspace_id`, `channel_id`, `author_slack_user_id`, `state`, `source_team_id`, `source_channel_id`, `source_ts`, `created_at` |
| `deletion_tombstones` | `workspace_id`, `channel_id`, `source_ts` |

書込みは `slack_users` の `avatar_content_type`、`avatar_bytes`、`avatar_fetched_at`、`avatar_retry_after` の4列に対するUPDATEだけ。メッセージ本文や表示名のSELECT、テーブル全体のUPDATE、INSERT・DELETE等は許可しない。対象の限定（version 1/2 は1チャンネル、version 3 はワークスペース）は設定とSQLの対象条件で行うもので、列権限自体による行単位制限ではない。

実行時はPUBLIC・継承・SET ROLEで到達できる権限も検査する。所有者、superuser、BYPASSRLS、ロール・DB作成等の強い権限、許可外の読書き、GRANT OPTION等を持つロールを拒否する。

`once` / `run` の実行条件はLinux、PostgreSQL 17、`pg_tde`、`default_table_access_method=tde_heap`、暗号化強制とWAL暗号化が有効であること。`slack_users` の実アクセスメソッドも確認する。

さらに、`pg_tde` 拡張に実際に所属する `pg_tde_is_encrypted(regclass) -> boolean` をカタログから特定し、スキーマ修飾して実行する。専用ロールにはこの検査関数のEXECUTEと、そのスキーマを利用できる権限が必要。同名の任意関数で代用せず、`slack_users` 本体・TOAST・各インデックスについてtrueを要求する。単に設定値や関数名が存在するだけでは合格しない。

## 関連実装

- 保存・候補・認可読出し: `crates/archive-adapters/src/avatars.rs`
- Slackと画像の取得: `crates/archive-sources/src/avatar.rs`
- 設定・CLI・周期処理・実行条件: `apps/slacklogger/src/avatar_runtime.rs`
- API: `apps/slacklogger/src/api.rs`
- 公開経路: `deploy/cloudflare/worker.mjs`
- 画面: `apps/slacklogger/web-ui/{index.html,app.js,style.css}`

## ワークスペースのアイコン

画面の左上のボタンとブラウザーのタブに、Slack のワークスペースのアイコンを表示する。無いときは、左上のボタンは名前の 1 文字目を、タブはアプリのアイコンを表示する。投稿者のアイコンと違い、DB には保存しない。

タブのアイコンは、左上のアイコンが読み込めた後に同じ経路へ切り替える。ログイン前、ログアウトの後、読み込めないときは、静的ファイルの `favicon.svg`（アプリの色の図形。ワークスペースの画像ではない）を出す。ブラウザーはタブのアイコンを手元に残すことがある。

- 取得：`scripts/ops/fetch_workspace_icon.py`（07PC）が、avatars の設定の token で `auth.test` と `team.info`（`team:read`）を呼ぶ。画像は `avatars.slack-edge.com` か `a.slack-edge.com` から、token を付けずに 1 回取る。256 KiB までの PNG・JPEG・GIF・WebP だけを受け付ける。
- 置き場：Web の設定ファイルと同じディレクトリの `workspace-icons/<ワークスペースの UUID>`（ディレクトリ 0700、ファイル 0600）。Web の設定の項目は増えない。
- 配信：`GET /api/v1/workspaces/{workspace_id}/icon`。そのワークスペースにログインしたメンバーだけに返す。ファイルが無い、権限が 0600 でない、画像として正しくない場合は 404。
- 更新：Slack のアイコンを変えたら台本を実行し直す。定期の更新はしない。Web の再起動は要らない。

```sh
python3 -I fetch_workspace_icon.py \
  --config ~/.config/slacklogger/trial-avatars/avatars-v3.json \
  --output-dir ~/.config/slacklogger/team-web/workspace-icons
```

`--check` を付けると、取得と検査だけをして何も書かない。

## オリジナルの絵文字

リアクションと本文の `:名前:` のうち、画像を保存してあるオリジナルの絵文字は画像で表示する。保存していない名前は文字のまま表示する。ブラウザーは Slack に接続しない。DB には保存しない。

- 取得：`scripts/ops/fetch_custom_emoji.py`（07PC）が、avatars の設定の token で `auth.test` と `emoji.list`（`emoji:read`）を呼ぶ。画像は `emoji.slack-edge.com` か `a.slack-edge.com` から、token を付けずに取る。取った画像は次の回に取り直さない。256 KiB までの PNG・JPEG・GIF・WebP だけを受け付ける。
- 毎日の実行：user unit の `slacklogger-custom-emoji.timer`（04:40）。台本 2 本（`fetch_custom_emoji.py`、`fetch_workspace_icon.py`）は `~/custom-emoji/` に置く。通信の失敗があると unit は失敗になり、次の回に取り直す。診断の `wsl.custom_emoji` が、timer の停止・無効、直近の実行の失敗、一覧の 30 時間以上の未更新を WARN にする。
- 置き場：Web の設定ファイルと同じディレクトリの `custom-emoji/<ワークスペースの UUID>/`（ディレクトリ 0700、ファイル 0600）。`index.json` が名前と画像を対応づけ、画像のファイル名は中身の SHA-256。`pg_tde` の暗号化と DB のダンプの対象ではない。
- Slack で消された絵文字：一度保存した名前と画像は残し、表示を続ける。取得を始める前に消されていた絵文字の画像は無い。
- 別名：画像のある絵文字の別名はその画像を、標準の絵文字の別名はその絵文字を表示する。
- 配信：`GET /api/v1/workspaces/{workspace_id}/emoji`（一覧）と `GET /api/v1/workspaces/{workspace_id}/emoji/{画像の SHA-256}`。そのワークスペースにログインしたメンバーだけに返す。Web は毎回ファイルを読むので、取得の後の再起動は要らない。

### 画面から外す

```sh
python3 -I -B ~/custom-emoji/fetch_custom_emoji.py \
  --config ~/.config/slacklogger/trial-avatars/avatars-v3.json \
  --output-dir ~/.config/slacklogger/team-web/custom-emoji \
  --hide '名前'
```

次の読み込みから、その名前と、同じ画像のほかの名前が文字の表示になる。`--unhide` で戻す。外した名前は `hidden.txt` に残り、毎日の取得では戻らない。画像のファイルは 07PC と写しに残る。`hidden.txt` を手で編集する場合は権限を 0600 のままにする。読めないと、オリジナルの絵文字がすべて文字の表示になる。

### 写し

Slack で消された絵文字の画像は取り直せないので、NixOS に写しを置く。手で実行する。展開は写しのファイルを消さない。

```sh
mkdir -p -m 700 ~/slack-custom-emoji
ssh slacklogger-wsl 'tar -C ~/.config/slacklogger/team-web -cf - custom-emoji' | tar -C ~/slack-custom-emoji -xpf -
```

07PC の置き場を作り直すときは、取得を実行する前に写しを戻す。先に取得すると、Slack で消された絵文字が一覧に入らない。
