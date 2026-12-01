# 参加チャンネル情報の同期（membership）

ログインした人が「どのチャンネルを閲覧できるか」を Slack の参加情報から更新する worker（`slacklogger-membership`）の正本。本番では user unit `slacklogger-team-membership` が動的モード（設定 version 2）で、収集対象の全チャンネル（公開・非公開）について周期 48 時間・有効期間 72 時間で同期している（2026-10-13 適用）。ログインと利用者登録は [Slack ログイン](slack-login.md) を参照する。

## 何を同期するか

```text
管理者が許可した利用者・チャンネル
  → Slack APIで所属・参加状況を全ページ取得
  → 完了した結果だけをPostgreSQLへ一括保存
  → 個別ログインした利用者の閲覧APIが現在の権限を確認
```

ログインは「誰か」の確認、membership同期は「どのチャンネルを閲覧できるか」の確認を担当する。
投稿を保存するCollector、ブラウザ画面の約60秒更新とは別の処理である。

- `workspace_id`／Slack team ID、`channel_id`／Slack channel IDと、利用者のprincipal／検証済みidentity link／Slack user IDを明示する。
- 同じ利用者を複数チャンネルへ設定できる。チャンネル固有の定数や本人専用処理を新workerへ持ち込まない。
- 対象は同一workspaceの通常公開チャンネルと、所有者が有効にした非公開チャンネル（`private_channel_policies` が有効で、チャンネル行が `kind='private'`）。DM、MPIM、Slack Connect／組織共有は拒否する。公開の対象に非公開の形の応答が来た場合も拒否する。
- DBの収集許可と、新鮮な参加情報が両方ある範囲だけを閲覧APIが返す。同期だけで収集対象やログイン許可を作らない。
- 設定された利用者だけを更新する。Slack応答に含まれる未設定利用者を自動登録しない。

## 取得と保存の条件

1. DBに保存された管理者設定と実行設定を照合し、期限付きの実行ID・世代を確保する。
2. `auth.test`でteam ID、`conversations.info`でチャンネルID・所属・種別を確認する。
3. `conversations.members`を200件／pageで巡回する。途中で全対象者が見つかっても最後まで確認する。
4. 対象者のうち参加している人について`users.info`でID・team・削除済み／bot等を確認し、最後にチャンネルを再確認する。
5. 完全な結果と、その取得を開始した実行ID・設定版・世代・時刻が一致したときだけ、対象者全員をactive／inactiveへ同一transactionで反映する。

取得位置だけで完了を推定しない。短いpage／空pageでも、明示的に空の`next_cursor`へ到達する必要がある。
cursor循環、重複member、異常形式、途中pageの失敗、サイズ・件数・時間上限では完了扱いにしない。
保存途中の失敗は全件rollbackする。別の新しい実行へ古い取得結果を使い回して鮮度を延長することも拒否する。

既定は最大10page／2,000member、応答1MiB、累計8MiB。取得componentの上限は設定可能だが、CLI v1はこの既定値を使う。
HTTPはSlack公式HTTPS endpoint固定、redirect／proxy不使用、1要求30秒、取得全体は最大300秒。
tokenや応答本文をエラーへ含めない。プロフィール・メール・画像はこの同期で保存しない。

## 失敗・脱退・再起動

| 状況 | 動作 |
|---|---|
| 完全取得で不参加／無効アカウントを確認 | 対象のmembershipをinactiveへ変更 |
| チャンネルのarchiveをSlackで確認 | 完了した負の結果として全対象者をinactiveへ変更 |
| 途中失敗・timeout | 前回成功した参加情報と、その確認時刻・有効期限は変更しない |
| 古い参加情報が期限切れ | 次のAPI照会からその情報では閲覧不可 |
| 429 | Retry-AfterをDBへ保存。通常backoffの上限で短縮しない |
| 認証・権限・設定不整合 | blockedとし、管理者の修正・明示再設定が必要 |
| worker停止・異常終了 | 未完了claimのleaseが切れるまで再取得を延期し、その後backoffを保存 |
| 管理設定から利用者を除外／同期を無効化 | 管理対象の閲覧権をそのtransactionで取り消す |
| チャンネルの参照先・種別等やworkspaceのteam IDを変更 | 旧対象の同期済み権限とclaimを無効化。元へ戻しても再設定＋新しい完全取得が必要 |

DBのmembership generationは増加し、閲覧APIの古いpagination cursorも無効になる。
対象チャンネルがなくなってもログインCookie自体の失効とは別で、`/me`は閲覧可能workspaceなしを返せる。
workspace内に一つも閲覧権がなければ、そのworkspaceの一覧／検索／status等は既存API契約に従い404となる。

## DB権限と管理

追加migrationは`migrations/0013_membership_sync.sql`。進行中claim、retry、設定版、最終完了情報は独立した`membership_sync_state`へ保存する。

- writerは専用の非owner role。SELECTと必要columnへのINSERT／UPDATEだけを与える。正確なgrantはmigration末尾に記載する。
- owner、広い権限を持つroleへ切替可能なrole、設定columnへ書き込めるrole、grant option付きroleは起動時に拒否する。
- Web閲覧roleへmembership書込み権限を追加しない。
- 管理用の別connectionで`PgMembershipSync::configure(scope, freshness_seconds, interval_seconds)`／`disable(scope)`を使う。workerに管理・migrationコマンドは設けない。
- 既存の別方式で作成した同じmembershipを自動的に引き継がない。移行対象を管理者が確認する必要がある。

管理・保存はREAD COMMITTEDと既存ログイン管理の共通advisory lockを使い、ネットワーク取得中はDB lockを保持しない。
DB操作全体10秒、SQL5秒、lock待機2秒。role検査後のDBAによる権限変更は運用上の管理対象である。
DDL／TRUNCATE等の保守時は、Web と同様に関連serviceを止めて行う。

## workerの設定と起動

独立binary：`slacklogger-membership`。設定は version 1（利用者を明示）と version 2（動的モード）がある。本番は version 2。

- version 2：`directory_scopes` に workspace・team と、対象チャンネルの DB UUID・Slack ID を固定する。利用者一覧は DB の利用者登録（directory）から読む。`method_minimum_intervals_ms`（8 要素、`SlackMethod::ALL` の順）が必須で、無いと `membership_configuration_invalid` で拒否する。設定と binary は同時に切り替える。
- version 1：利用者を `viewers` に明示する旧形式。以下は架空の例。

```json
{
  "version": 1,
  "database_url_file": "/absolute/private/membership-db.txt",
  "slack_token_file": "/absolute/private/membership-token.txt",
  "acquisition_timeout_seconds": 240,
  "scopes": [{
    "workspace_id": "00000000-0000-0000-0000-000000000001",
    "slack_team_id": "TEXAMPLE",
    "channel_id": "00000000-0000-0000-0000-000000000002",
    "slack_channel_id": "CEXAMPLE",
    "viewers": [{
      "principal_id": "00000000-0000-0000-0000-000000000003",
      "identity_link_id": "00000000-0000-0000-0000-000000000004",
      "slack_user_id": "UEXAMPLE"
    }]
  }]
}
```

設定file・参照fileは実行ユーザー所有、0600、通常file、single-link、絶対・symlinkなしpath。
設定本体は1MiB以下、scopeは1〜128、各scopeの利用者は1〜1,024人。対象チャンネルの重複は拒否する。
取得timeoutは1〜300秒、省略時240秒。未知field／重複fieldや、直接のtoken・DB URL設定は拒否する。
DBは同一hostのloopback IPまたはUnix socketに限定し、`PG*`環境変数や既定passfileを利用しない。

```sh
slacklogger-membership --config /absolute/private/settings.json check
slacklogger-membership --config /absolute/private/settings.json once
slacklogger-membership --config /absolute/private/settings.json run
```

`check`はfileの検査だけでDB／Slackへ接続しない。`once`／`run`は実行環境と対象を確定してから使う。
`once`は各scopeを1回確認し、DBのretry期限前なら取得せずdeferredとなる。
`run`は順に処理し、1〜30秒のidle待機を挟んでDBの期限を確認する。期限前の確認はSlack requestを発生させない。
SIGINT／SIGTERMで進行中の取得や待機を中断し、poolとruntimeの終了にも各2秒の上限を設ける。
途中まで完了した別scopeの結果は保持し、進行中scopeを部分保存しない。

同期間隔・鮮度はworker JSONでなく、`membership_sync_state`の`interval_seconds`／`freshness_seconds`列（管理者のDB設定）。worker JSONに周期・鮮度のキーはない。
鮮度60〜604,800秒（7日）、間隔1〜604,800秒かつ鮮度より短いことを要求する（`validate_configuration`。試用管理`slacklogger-trial-admin`も同じ検査を共有する）。DBの列制約はmigration `0020_membership_freshness_limits.sql`で3,600秒から604,800秒へ広げた。

固定値（`archive-core`の`MEMBERSHIP_INTERVAL_SECONDS`／`MEMBERSHIP_FRESHNESS_SECONDS`）:

| 対象 | 周期 | 有効期間 |
|---|---|---|
| 参加情報（チャンネルごと） | 172,800秒（48時間）。次回は完了時刻＋周期 | 259,200秒（72時間）。取得開始時刻から数える |
| 利用者登録（directory） | 21,600秒（6時間） | 345,600秒（96時間） |

- directory再構成が新しく作る`membership_sync_state`行は上の参加情報の値で作る。既存行の値は再構成で変えない。既存行は[owner SQL](#既存行の値の移行owner-sql)で移す。
- 公開される期限は`min(取得開始＋有効期間, directory証拠の期限)`。directoryの有効期間が短いと参加情報も短くなるため、動的モード（`slacklogger-directory`のv2）は起動時に`directory freshness ≥ 参加情報の有効期間 + directory周期 + 12時間`を検査し、満たさない設定を`directory_configuration_invalid`で拒否する（72+6+12=90時間 ≤ 96時間）。
- 取得の失敗後の再試行は`周期×2^(失敗回数-1)`を1,800秒で打ち切る。周期が48時間でも失敗後の再試行は最大1,800秒間隔。失敗は`memberships.fresh_until`を延ばさない。
- 位相をずらす仕組みは設けない。完了時刻基準の`next_attempt_at`がDBに残るため、約6秒ずつずれて約14分幅に分散し、worker再起動でも一斉再取得しない。同時に全行を設定した直後だけ、約14分の最初の波が起きる。
- webの閲覧判定は従来どおりSQLで`fresh_until > now`を見る。期限切れ・取得失敗・部分取得は拒否のまま（fail-closed）。

## 200人程度での注意点と保証範囲

1つのtransportを全scopeで共有し、methodごとに間隔を空ける。`users.info`は750ms間隔なので、
参加している対象者200人では、その要求開始間隔だけで約149秒を要する。実際には応答待ち時間も加わる。
48時間周期／72時間有効の余裕は24時間で、取得時間（最大約5分）・順番待ち（最大約20分）・失敗後の再試行（30分刻み）を吸収する。
旧試用値の600秒／120秒は、240秒近い取得・複数scopeの順番待ち・失敗が続くと鮮度切れが起こり得た。
「間隔＜鮮度」だけで途切れない閲覧を保証せず、実対象数と取得時間を測って調整する。

- Slackの全pageを取得しても、巡回中の変更を含まない原子的な時点snapshotではない。
- Slack の方式ごとの最小間隔は DB の共有予算（migration 0017）で Collector・directory と組み合わせる。
- 脱退は次の完全同期、または前回証拠の期限切れで反映される。Slack上の操作と同時ではない。許容する遅延は、チャンネルからの退出が正常時で最大48時間＋約20分、取得失敗が続く場合は最後の成功取得から最大72時間、ワークスペース退会はdirectory更新で最大6時間（directory停止時は最後の成功から最大96時間）。新規参加者の追加表示は最悪で約54時間（directory登録の最大6時間＋次回の参加情報取得）。
- APIは照会時点の権限を適用する。すでに許可済みの進行中応答や、閲覧・保存済み情報を回収する保証はない。
- 200人規模での取得時間は未測定。

## 既存行の値の移行（owner SQL）

48 時間・72 時間への移行は 2026-10-13 に本番へ適用済み。以下は値を再び変えるときの手順。`configure`を呼ぶ管理コマンドは本番にない。既存の`membership_sync_state`行を新しい値へ移すには、オフライン生成器で作るowner SQLを使う。

```sh
python3 -I -B scripts/migrate_membership_freshness.py --out-dir /ABS/OWNER_0700_DIR
```

- 生成だけを行い、SQL・DB・Slackへは接続しない。出力は`membership-freshness-{body,verify,dry,apply,check}.sql`と`membership-freshness-receipt.safe.json`（新規・0600）。`--membership-freshness`（既定259200）、`--membership-interval`（既定172800）を指定できる（60〜604800秒、間隔＜有効期間）。
- 値は`membership-freshness-dry.sql`／`-apply.sql`の`\set`行で定義するpsql変数として束縛し、他のファイルは`:'名前'::integer`で参照する。`\copy`・CSVは使わない。dryは`ROLLBACK`、applyは`COMMIT`で終わる。psqlは出力ディレクトリで実行する（`\i`は相対パス）。
- 更新対象は新しい値と異なる既存行のUPDATEだけ。`freshness_seconds`／`interval_seconds`を設定し、claim中の行のCHECK（`fresh_until = observed_at + freshness`）を保つため`run_id`・`observed_at`・`fresh_until`・`lease_expires_at`をNULL、`fence`を+1、有効で停止していない行は`next_attempt_at`を現在時刻にする（最初の波）。`memberships`、`workspace_directory_*`、scope列、失敗履歴、`last_completed_*`は変更しない。同じ値の行は触らないため、再実行しても何も変わらない。
- 事前検査（不一致は中止）：migration 0020が`_sqlx_migrations`にあること、行が1件以上あること、有効な期限内のclaim（`lease_expires_at`が未来）がないこと（参加情報workerを先に停止する）、同じworkspaceのdirectory行が`freshness ≥ 設定した有効期間 + directory周期 + 12時間`であること（directoryを先に切り替える）。
- 更新後の検証（同一transaction内）：全行が新しい値、更新行のfence+1・claim解除・他列の不変、更新対象外の行は完全に不変、`memberships`・`workspace_directory_state`・`workspace_directory_accounts`のダイジェスト不変、channels・collection_targets・channel_grants・workspace_directory_targets・sessionsの件数不変。件数だけを出力する。
- 適用後の確認は`membership-freshness-check.sql`（読み取り専用。`psql -v ON_ERROR_STOP=1 -v mfr_freshness=<秒> -v mfr_interval=<秒> -f ...`）。
- `workspace_directory_state`の値はSQLで変えない。directory workerが次のreconcileで設定値（周期21600秒・有効期間345600秒）へ更新する。

適用順序は、migration 0020 → directoryを新しい設定で起動し最初のreconcileが成功 → 参加情報workerを停止したままdry → apply → 参加情報workerを起動、の順。旧bundleのまま緩和値を持つdirectory設定を使うと旧binaryが範囲外として拒否するため、binaryと設定は同時に切り替える。戻す場合は旧bundleと旧設定へ戻し、必要ならowner SQLの値を600／120に指定して生成し直す（claim解除と`next_attempt_at`の更新を伴う）。`memberships`に残る長い`fresh_until`は失効まで残る。

## 公式仕様（確認日 2026-10-08）

- [conversations.members](https://docs.slack.dev/reference/methods/conversations.members/) — cursor 終端まで取得。
- [conversations.info](https://docs.slack.dev/reference/methods/conversations.info/) — channel ID・種別・`context_team_id` の確認。
- [users.info](https://docs.slack.dev/reference/methods/users.info/) — `users:read`。メールの scope は不要。
