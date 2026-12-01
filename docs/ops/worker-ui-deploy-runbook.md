# 公開 UI（Worker）と Web・worker のバンドルの配布手順

公開 UI（Cloudflare Workers の静的アセットと中継）と、WSL の Rust Web（API）・各 worker（directory、membership、avatars）のバンドルを切り替えて反映する手順です。ホスト名、Worker の版の ID、アカウント ID、service ID、ハッシュ値は書きません。実行時に確かめます。個別の実績値は `.local-notes/handoff.md`（Git 管理外） を参照してください。

## 0. 原則

- 本番操作は 1 つの担当だけが行う。WSL のサービスの切替、Worker への反映、ロールバック、公開範囲に関わる操作は、利用者本人の回答を記録してから行う。以前の承認の流用や、転送された承認は使わない。
- 反映は、固定した source（コミット、またはファイル一覧と各 SHA-256）から行う。作業ツリーから直接配信しない。
- 順序は **Rust Web（API）→ Worker（UI）**。新しい UI は新しい API の応答を前提にする。旧 API は未知のクエリを拒否せず無視するため、逆順だと誤表示になり、エラーにならず気付きにくい（2026-10-13 の調査）。
- 証跡（受領記録、manifest）は Git の外の永続の場所（NixOS の `.local-notes/evidence/` など）に置く。一時領域に置かない（2026-10-13 に Mac の再起動で一時領域の証跡が消え、10-10 の反映の台本を再実行できなくなった）。

## 1. 前提の確認（読み取りのみ）

1. 対象を固定する。
   - 静的アセット: `apps/slacklogger/web-ui/` の index.html、app.js、style.css、slack-mrkdwn.js、emoji-data.js、robots.txt、favicon.svg と `.assetsignore`（配信されるのは `.assetsignore` が許すファイルだけ）。
   - Worker: `deploy/cloudflare/worker.mjs`（読み取りの経路のパスだけで判定し、クエリはそのまま中継する）。
   - API の変更内容。
2. Wrangler の設定を使い分ける。
   - `deploy/cloudflare/wrangler.local.trial.toml`: 本番用（Git 管理外。`wrangler.example.toml` から作る。service ID などを含む）。中継先は WSL の web（127.0.0.1:8086）。
   - `deploy/cloudflare/wrangler.static.toml`: `PRIVATE_PROXY_ENABLED = "false"`。**UI の更新には使わない**。反映すると中継が止まり、ログインと閲覧が止まる。
3. Wrangler の版は `deploy/cloudflare/package.json` の固定（4.153.0）。`--dry-run`、`versions list`、`rollback` が使えることを確かめる。
4. 実行するホストと認証: NixOS から §3.5 の台本で反映する。認証は権限を絞った API トークンで、置き場は NixOS の `~/.config/slacklogger-cloudflare/`（Git 管理外、700。中の `api-token`・`account-id`・`wrangler.local.trial.toml` は 600）。Mac から反映する場合は Wrangler の OAuth を使い、ログインは `scripts/ops/cloudflare-login.cjs`（利用者がブラウザで承認する。エージェントは承認を代行しない）。
5. 公開版の HTTP 応答（GET のみ）の SHA-256 を、固定した source と比べる。差があれば、現行の版との差分を確かめてから進む。
6. ローカルの試験（Cloudflare に接続しない）:
   - `cd deploy/cloudflare && npm test`（`node --test worker.test.mjs`）
   - `node --test apps/slacklogger/web-ui/tests/static_contract_test.cjs`（リポジトリの直下から）
   - ブラウザ試験を行う場合は、実 Slack へ接続しない設計かを冒頭で確かめる。

## 2. Rust Web（API）の切替（WSL）

添付の配信を反映した後（[添付の保存と配信の反映](attachment-storage-runbook.md) の f）は、その変更を含むソースから build する。含まない版を出す・戻すときは、先に `scripts/ops/owner-grants/attachments_web_log_revoke.sql` を適用する。適用しないと、その版の Web は起動できない。

1. 06PC の WSL で新しいバンドルを作り、sha256 を照合して 07PC へ写す。ビルドは登録済みの cache を再利用し、`docs/rust-build-storage.md` と AGENTS.md の容量の規則に従う。ソースの送り方は `docs/ops/wsl-source-sync.md`、段階的な展開は `docs/ops/staged-rollout-runbook.md`。
2. 設定の検査（DB にも Slack にも接続しない）: `<新バンドル>/bin/slacklogger-web --config <team-web の設定> check`。
3. DB の確認: 新しい source が前提とする migration が、本番 DB の適用状況と合うかを確かめる。migration は起動時に適用しない（§5）。
4. 切替の前に、現行の定義を控える: `systemctl --user cat slacklogger-trial-web-team > <控えのファイル>`（WSL 内、0600）。
5. 切替（承認が要る。web は数秒止まる。tunnel は止めない）: 永続 unit の ExecStart（unit ファイルまたは drop-in）を新しいバンドルへ向け、`systemctl --user daemon-reload` の後に `systemctl --user restart slacklogger-trial-web-team`。
6. 確認:
   - `systemctl --user show slacklogger-trial-web-team -p ActiveState,NRestarts` が active・増加なし。
   - 匿名の `GET /api/v1/me` が 401。
   - 旧 UI の経路（新しいパラメータなし）が従来どおり応答し、新しい経路の応答に新しいフィールドが含まれること（合成のセッションを使う試験で確かめる。本人のセッションは使わない）。
   - ログイン済みの利用者のセッションが切替の後も続くか（セッションは DB にある）。

## 3. Worker（UI）の反映

### 3.1 準備

1. 固定した source から、変更できない artifact ディレクトリを作る（0700、中は読み取り専用）。
   - 入れるもの: 静的アセットのファイルと `.assetsignore`、`worker.mjs`、`worker.test.mjs`、2 つの設定ファイル（本番用と静的用）。
   - 各ファイルの SHA-256 を照合し、manifest を作る。artifact の外に配信の候補（試験、隠しファイル、symlink）が無いことを確かめる。
2. 環境変数: `WRANGLER_SEND_METRICS=false`、`WRANGLER_WRITE_LOGS=false`、`WRANGLER_LOG_SANITIZE=true`、`CLOUDFLARE_AUTH_USE_KEYRING=true`。`CLOUDFLARE_ACCOUNT_ID` は利用者が実行時に渡す（ファイルに書かない）。トークン系の環境変数（`CLOUDFLARE_API_*` など）は消す。
3. 反映の前に、配信中の版を記録する: `wrangler deployments list`（ロールバックの戻り先。手順書に固定の ID を書かない）。

### 3.2 dry-run（任意・ローカル）

`wrangler deploy --dry-run --config wrangler.local.trial.toml --outdir <作業用>` で、バンドルと配信の対象が想定のファイルだけであることを確かめる。dry-run は反映ではない。

### 3.3 本番の反映（承認の後・artifact ディレクトリで）

```
cd <artifact>/deploy/cloudflare
node <repo>/deploy/cloudflare/node_modules/wrangler/bin/wrangler.js deploy --config wrangler.local.trial.toml --var PRIVATE_PROXY_ENABLED:true
```

- 出力の `Current Version ID` を記録する。出力に公開 URL が含まれることを確かめる。
- 反映の前後で artifact の SHA-256 を照合する（改変されていないこと）。

### 3.4 反映後の検証（GET などの読み取り）

1. 公開の各経路（`/`、`/index.html`、`/app.js`、`/style.css`、`/slack-mrkdwn.js`、`/emoji-data.js`、`/robots.txt`、`/favicon.svg`）の SHA-256 が、固定した source と一致する。
2. `GET /auth/slack/config` が 200、`GET /api/v1/me` が 401、`GET /internal/health/ready` が 404（内部用は公開しない）。
3. 不正な入力が拒否される（Origin の無い POST が 403、callback の不正な query が 400 など）。
4. ログイン開始の POST（`/auth/slack/start`）が 303 で Slack へ送られ、Secure・HttpOnly の Cookie が付く（Slack の画面は追わない）。
5. ブラウザでトップを開き、ログインボタンが出ること、横にはみ出さないこと。
6. 本人のログインと新しい表示の確認は、利用者本人が行う。エージェントは Slack のログイン操作、パスワード、Cookie の値を扱わない。

### 3.5 NixOS の台本

`scripts/ops/cloudflare_worker_deploy.py` が §3.1〜3.4 の照合、dry-run、反映、確認をまとめて行う。リポジトリの直下で実行する。

```
D='nix shell nixpkgs#nodejs_22 -c python3 -B scripts/ops/cloudflare_worker_deploy.py'
B='--bundle <書庫> --bundle-sha256 <64 桁>'
python3 -B scripts/ops/cloudflare_worker_deploy.py --check-files        # 置き場だけを調べる
${=D} --dry-run ${=B}                                                   # トークンを読まない
${=D} --status ${=B} --expect-version <今の版の先頭 8 文字>             # 読み取り
${=D} --deploy ${=B} --expect-version <今の版の先頭 8 文字>             # 反映（毎回、承認が要る）
${=D} --rollback ${=B} --expect-version <今の版> --to-version <戻し先>   # 戻す（承認が要る）
```

- `${=D}` は zsh の書き方（bash では `$D`）。
- 書庫は、`SHA256SUMS` と、静的アセット 8 個、`worker.mjs`、`package.json`、`package-lock.json` を 1 つの最上位ディレクトリに入れた `.tar.gz`。ファイルの一覧が違うと止まる。
- 本番用の設定は sha256 の先頭が台本の `CONFIG_SHA256_PREFIX` と同じときだけ使う。設定を変えたら、確かめてからこの値を直す。
- トークンとアカウント ID は wrangler の子プロセスの環境変数にだけ渡す。`cat` などで中身を表示しない。ファイルは実行ユーザーが読めるので、同じユーザーで動くエージェントも読める。
- wrangler を直接実行しない。出力にメールアドレス、公開 URL、アカウント ID が出る。台本は wrangler の出力を表示せず、失敗したときだけ末尾を伏せ字にして出す。
- 反映の後は、版、7 経路の指紋（書庫のファイルから計算）、3 経路の状態（200、401、401）を確かめる。不合格なら 60 秒後にもう一度確かめ、それでも不合格なら戻し方を表示して止まる。自動では戻さない。
- 戻し先は、Wrangler の一覧（直近 10 件）にある版に限る。戻した後は指紋が表示されるので、戻し先の版の記録と比べる。`emoji-data.js` か `favicon.svg` を持たない版へ戻すと、その経路は 404 になり、合否には含めない。

トークンの権限（Account API token）:

| 対象 | 権限 | 根拠 |
| --- | --- | --- |
| この Worker だけ（Specified Workers） | Editor | [Workers roles and permissions](https://developers.cloudflare.com/workers/authorization/workers/)（`wrangler deploy` と `wrangler rollback` は対象の Worker の Editor） |
| アカウント | Connectivity Directory Bind | [VPC の Troubleshoot](https://developers.cloudflare.com/workers-vpc/reference/troubleshooting/)（無いと error 10196）、[VPC Services の Required roles](https://developers.cloudflare.com/workers-vpc/configuration/vpc-services/) |

このトークンで Worker のコードを差し替えられるので、漏れた場合は管理画面ですぐに削除する。

## 4. ロールバック（承認が要る）

- Worker: §3.1 で記録した配信中の版へ戻す（`wrangler rollback <version-id>` または `wrangler versions deploy <version-id>@100%`。実行前に `wrangler versions list` と `--help` で確かめる）。中継を有効にした設定のまま戻す。`wrangler.static.toml` で戻さない（中継が止まる）。
- Worker だけ戻しても、API が新版なら旧 UI は従来どおり動く。
- Rust Web・worker: §2 の控えの定義に戻し、`daemon-reload` の後に restart する。旧バンドルが残っていることを切替の前に確かめる。添付の配信を含まない版の Web へ戻すときは、§2 の冒頭の REVOKE を先に適用する。

## 5. Web・worker のバンドル切替の要点（2026-10 の展開の教訓）

2026-10-12 の参加情報の 48 時間化と、10-13 のユーザー名の解決（v3）の展開から、今後も使う点です。

- 順序: migration（DDL）→ 権限の付与（列の GRANT など）→ データの投入（dry → 件数の確認 → apply）→ 新しい設定 → 新しいバンドルの起動。権限が無いまま新しいバンドルを起動すると、起動時の検査で止まる（fail-closed）。
- migration は新しいバンドルで実行する。旧バンドルは未知の版の migration で失敗する。DDL の巻き戻しはしない前提で、追加だけの変更にする。
- 設定の版とバンドルは同時に切り替える。旧バンドルは新しい設定を、新しいバンドルは旧い設定を拒否することがある。ロールバックでは、旧バンドルに旧い設定を組み合わせる。
- 同じ worker の旧と新を同時に動かさない（停止を確かめてから起動する。例: `pgrep -c -f slacklogger-avatars` が 0）。
- 起動直後に検査の失敗が続いたら、再起動の繰り返しを止める（`systemctl --user stop`）。原因を確かめてから戻すか進める。
- サービス用の DB の役で、稼働中に検査の接続をしない。役ごとに接続数の上限があり、本番の worker の接続を奪うことがある（10-13 に "too many connections for role" が出た）。読み取りは所有者の経路で `BEGIN READ ONLY` を使う。
- 変更する表は、変更の前に退避する（数十行なら CSV を 0600 で。全量のダンプは本文を含むので暗号化し、リポジトリと Git の外に置く）。
- directory と membership を止めてよい時間は、期限（fresh_until）の残りで決まる。directory の期限が切れると新規ログインとセッションの検証が拒否され、membership の期限が切れると該当チャンネルが閲覧できなくなる。止める前に残りを確かめる。
- collector を計画して再起動するときは、要約行（`round=`）の直後に行う。
- バンドルを変えたら、自動登録の drop-in の雛形（`deploy/linux/auto-register/*.tmpl`）も同じバンドルに合わせる（`docs/ops/auto-register-new-channels.md`）。
- 切替の後の確認: unit が active、`NRestarts` が増えていない、各 worker の周期の行で失敗が 0、公開側の `/` が 200、`/api/v1/me` が 401。画面の確認は利用者本人。

## 6. リスク

- Wrangler の認証の期限切れ、または別アカウントへの誤った反映（アカウント ID を実行時に確かめる）。
- `wrangler.static.toml` の誤用による中継の停止。
- Rust Web の再起動による一時的な API の停止。
- 旧 UI と新 API の組み合わせ（順序を守れば安全。逆順は誤表示）。
- 固定していない source からの配信による再現性の欠如。
- 証跡の消失。

## 7. 承認が必要な項目

1. 06PC の WSL での Rust のビルド（CPU・ディスクの使用。cache と容量の見積り）。
2. Rust Web・worker のバンドルの切替と再起動（ログイン中の利用者への影響）。
3. DB の変更（migration、GRANT、データの投入）と、変更前の退避ファイルの作成。
4. Wrangler の再ログイン（利用者がブラウザで承認する）。
5. Cloudflare Worker への反映（公開 URL の内容を変える操作）。
6. ロールバック。
7. 本人の Slack ログインと画面の確認（利用者本人の操作）。
