# 投稿者・メンション名の解決（パート1: 旧ログ補完のDBと取込）

本書は、投稿者の表示名を旧ログ（Slack exportの `users.json`）から補う仕組みの、実装済みの範囲を記す。
設計の全体像はリポジトリ外のローカルメモにある（Git の対象外）。

## 実装の範囲

| 項目 | 状態 |
|---|---|
| migration `0021_user_resolution.sql`（DDLのみ） | 実装済み。Macの使い捨てPostgreSQL 17で適用を確認 |
| 旧ログ取込のowner SQL生成器 `scripts/generate_legacy_user_sql.py` | 実装済み。合成データで検証 |
| メンションの名前解決（API・web-ui） | 実装済み（パート2）。下記「メンション解決」。Postgres試験はMacでは未実行 |
| アイコン取得対象の全収集チャンネル化（設定 version 3） | 実装済み。Macの使い捨てPostgreSQL 17で合成データにより検証（正式WSL検証・本番適用は未実施） |
| 本番DBへの適用・権限付与・実際の `users.json` の取込 | 2026-10-13 時点で未実施。その後の適用の有無は要確認 |

## migration 0021

- 新表 `legacy_user_profiles`: 主キーは `(workspace_id, slack_user_id)`。列は `display_name`（NULL可、1〜256文字）、`deleted`、`is_bot`、`is_app_user`、`source_sha256`（取込元ファイルのSHA-256）、`imported_at`。
- 保存しない項目: 画像URL、ハンドル名（`name`）、メール、電話、タイムゾーン、その他の認証・プロフィール項目。
- `REVOKE ALL ... FROM PUBLIC, slacklogger_app` を実行する。`0001` の既定権限で新表にアプリ役のDMLが付くため、0016・0017と同じく取り消す。Web役への列GRANTは migration に書かない。
- `slack_users` に `avatar_retry_after timestamptz`（NULL可、既定値なし）を追加する。既存行は変更しない。画像取得の再試行を抑える用途に使う。
- TDEは既定のアクセスメソッドに従う（0008と同じ）。TDE環境での暗号化確認は未実施。

### 付与すべき列権限（別途、ownerが審査後に実行する）

- Web役: `legacy_user_profiles` の `workspace_id, slack_user_id, display_name, deleted, is_bot` の列SELECTのみ。`is_app_user` と `source_sha256` は付与しない。
- 画像更新役（avatar refresher）: `slack_users` の `avatar_retry_after` のSELECTとUPDATE（0014の既存付与に加える）。
- どのアプリ役にも `legacy_user_profiles` のINSERT・UPDATE・DELETEは付与しない。書き込みはownerの取込だけが行う。

### ロールバック

- 参照するバイナリがない時点で、`DROP TABLE legacy_user_profiles;` と `ALTER TABLE slack_users DROP COLUMN avatar_retry_after;` を実行する。
- 旧ログ由来の名前だけが消える。`slack_users` の現行値には影響しない。

## 旧ログ補完の仕様

名前の解決順（API実装時に適用する。設計書 2.0）:
1. `slack_users.display_name`（trim後が非空の現行値）
2. `legacy_user_profiles.display_name`（旧ログ由来）
3. 未解決

取込時の表示名は、次の順で最初の非空値（trim後）を1列に保存する: `profile.display_name`、`real_name`（最上位）、`profile.real_name`。どれも空なら NULL。
設計書 2.3.1 は `profile.display_name` → `profile.real_name` → `real_name` の順を示しており、この順との食い違いは未確定の論点である（実装は依頼された順を採った）。

入力の検査（1つでも外れると、取込全体を中止する）:
- 上限は1,000人。0人は拒否する。
- 必須キー: `id`、`team_id`、`deleted`、`is_bot`、`is_app_user`。フラグは真偽値であること。
- `id` は `^[UW][A-Z0-9]{8,20}$`。重複は拒否する。
- `team_id` は全員で同じ値であること。ワークスペースの `slack_team_id` と一致しない場合は、SQLの事前検査で中止する。
- 名前は trim 後 256文字以下、制御文字・代理文字・未割当・私用領域の文字を含まないこと。
- JSONの重複キーと非有限数は拒否する。入力ファイルはリポジトリ外の絶対パスで、SHA-256で固定する。

挿入の規則:
- `slack_users` に行がある利用者は取り込まない（現行値を優先する）。
- 既存の `legacy_user_profiles` 行は上書きしない（`ON CONFLICT DO NOTHING`）。同じ入力を2回適用すると、2回目は0件挿入になる。
- 取込の前後で既存行のダイジェストを比べ、変わっていれば中止する。

## メンション解決（API・web-ui）

一覧・スレッド・検索の応答トップレベルに、次の2つの加算キーを返す（既存のキーは変えない）。

- `user_names`: Slackユーザー ID → 表示名（文字列）のobject。
- `user_names_truncated`: 上限を超えて一部のIDを省いた場合に `true`。通常は `false`。

対象のIDと解決順:

- 対象は、その応答に含まれるメッセージの投稿者IDと、`slack_mrkdwn` 本文中の `<@ID>` / `<@ID|表示名>` のID。スレッドは親と返信、検索はヒットしたメッセージを対象とする。
- `<!subteam^...>`、`<#...>`、`<!here>` などは対象外。ID形式は `^[UW][A-Z0-9]{8,20}$`。重複は除く。
- 1応答あたり最大500 ID。超えた分は含めず `user_names_truncated: true` とする。
- 解決順は `slack_users.display_name`（trim後が非空）→ `legacy_user_profiles.display_name`（同じワークスペース）→ 無し（キーを返さない）。`deleted` や bot の値では解決を止めない。
- 他のワークスペースの名前は使わない。認可済みの応答に現れたIDだけを引き、任意のユーザーIDを引く公開APIは作らない。
- 既存の `author.display_name` は変更しない。旧ログ由来の名前は、投稿者の表示には使わない。`user_names` は各メッセージには入れない。
- 解決は1クエリで行う（ID配列の `unnest` と `LEFT JOIN`。ワークスペースIDで絞る）。

web-ui（`app.js`）:

- 読込・検索・スレッドのたびに `user_names` を名前マップへマージし、メンションの表示名に使う。読込済みの投稿者名は、無いIDだけの補助に使う。どちらにも無いIDは「名前未取得」のまま表示する。
- 名前マップと描画用の文脈は、状態が変わったときだけ作り直す。カードごとに全件を走査しない。
- ログアウト・ワークスペース切替・セッション失効で名前マップを消す。
- 名前は `textContent` として挿入する（HTMLとして解釈しない）。

互換性と権限:

- 旧web-uiは未知のキーを無視する。新web-uiは `user_names` が無い旧APIの応答でも従来どおり動く。
- 新しい読み取りは `legacy_user_profiles` の `workspace_id, slack_user_id, display_name, deleted, is_bot` の列SELECTだけ。Web役の起動時検査（`check_role`）がこの列権限を要求する。付与はownerがmigration 0021の適用後に行う。
- `slack_users` は既存の権限のまま。

検証の状況（2026-10-13、Mac、合成データのみ）:

- Rust単体: `archive-core` の mentions（ID抽出の境界・重複・上限・`|表示名`付き・対象外の形式、Rustと同じ固定ケース）、`archive-adapters` の user_names（ID収集の上限・優先順位・JSON形状）。
- Postgres試験: `crates/archive-adapters/tests/postgres_store.rs` の `postgres_user_names_come_only_from_authorized_references_with_priority`（可視性、優先順位、他ワークスペースの非解決、thread・searchを含む）。Macでは実行していない（`localhost:55432` は別の検証用コンテナが使用中で、専用DBを確保できなかった）。この試験は `TEST_DATABASE_URL` と `TEST_APP_DATABASE_URL` が無いと skip ではなく失敗する（既存の `postgres_store.rs` と同じ流儀）。DB動作の確認は正式WSLでの実行結果による。
- Node静的契約（`static_contract_test.cjs`）14件と、ブラウザ試験（`browser_ui_test.cjs`）28件が合格。ブラウザ試験には、`user_names` ありで名前に置き換わる試験と、無い旧APIで従来表示のままの試験を含む。

## 運用手順（dry → apply）

前提: migration 0021 がowner承認のもとで適用済みであること。取込前にバックアップを取ること。

1. 生成（オフライン。ファイルを書くだけで、SQLは実行しない）:

   ```sh
   python3 scripts/generate_legacy_user_sql.py \
     --workspace-id <ワークスペースUUID> \
     --users-json <users.jsonの絶対パス（リポジトリ外）> \
     --users-sha256 <users.jsonのSHA-256> \
     --out-dir <既存の0700ディレクトリ（リポジトリ外）>
   ```

2. 出力先で、dry（ROLLBACKされる）を実行する。接続方法は承認済みのownerの手順に従う。

   ```sh
   cd <out-dir> && psql -v ON_ERROR_STOP=1 -f legacy-user-dry.sql <承認済みの接続先>
   ```

3. dryの件数（入力・現行値による除外・挿入予定）を確認し、承認を得てから apply（COMMIT）を実行する。

   ```sh
   psql -v ON_ERROR_STOP=1 -f legacy-user-apply.sql <承認済みの接続先>
   ```

4. 実行後は `legacy-user-*.sql` を削除する。生成物には名前がbase64で入っている（平文ではない）。

出力（標準出力・receipt）は件数とSHA-256だけで、氏名・ID・ハンドル・メールを含まない。psqlの結果表も件数だけを返す。

## アイコン取得（設定 version 3）

アイコン取得の対象を、設定したワークスペースの全収集チャンネルの投稿者へ広げる。設定の形式・取得の仕組みは [slack-avatar-cache.md](slack-avatar-cache.md) の「取得・更新処理」「CLIと設定」を参照する。

### 対象と除外

- 対象: 同じワークスペースで `collected`、`kind <> 'unknown'`、`collection_targets.enabled` のチャンネルにある、閲覧可能な投稿（`state='visible'`、削除トゥームストーン無し）の投稿者。
- 除外: 削除済み（`deleted`）、bot（`bot_id`）、保存から24時間以内の画像、再試行待ち（`avatar_retry_after` が未来）。
- 旧ログ（`legacy_user_profiles`）の利用者には画像を取得しない（設計どおり、`slack_users` の行がある利用者だけが対象）。

### 権限（owner が審査後に付与する。役名は配置時に確定）

既存の列権限（migration 0014）に次を加える。付与前に新しい binary を動かさない。新しい binary は version 1/2 でも、これらの列権限が無ければ起動を拒否する。

- `slack_users` の `deleted`、`bot_id`、`avatar_retry_after` の SELECT。
- `slack_users` の `avatar_retry_after` の UPDATE。
- `messages` の `created_at` の SELECT（候補の並び順に使う）。

### 移行手順（binary と設定は同時に切り替える）

1. 上記の列権限を付与する。
2. 現行の version 2 の設定ファイルと旧 binary を退避する（ロールバック用）。
3. `slacklogger-avatars` を止め、同じワークスペースの旧 worker が残っていないことを確認する。
4. 新 binary と version 3 の設定を配置する。`check` で `avatar_check_ok mode=shared_budget scope=workspace` を確認する。
5. `once` で1周期を実行し、`avatar_cycle` の件数を確認してから `run` で起動する。
6. ロールバック: `slacklogger-avatars` を止め、旧 binary と退避した version 2 の設定を一緒に戻して起動する。version 3 の設定を旧 binary に渡さない（旧 binary は `channel_id` を必須とし、version 3 を拒否する）。

### 所要時間と初回の見積り

利用者提供の件数に基づく目安で、本番では未計測。

- 1周期: 上限60人 × `users.info` の3秒間隔 ≒ 3〜4分（画像取得の時間と、周期内の短い予算待ちを含む。短い待ちは周期内で行い、次の周期までの15分待機を挟まない）。
- 初回（未保存138人）: 60人/周期で3周期。周期間隔15分を2回挟むため、完了まで約35〜40分の見込み（周期の処理時間を含む）。
- 定常（投稿者166人、24時間周期）: `users.info` は1日あたり約8.3分。membership・directory と共有予算を使うため、本番前に両者の `users.info` 件数を計測し、必要なら上限を下げる。

## プライバシー

- 氏名は個人情報として扱う。生成器の標準出力・stderr・receiptには、氏名・ID・チーム・ワークスペースUUIDを出さない（拒否の理由は固定コードのみ）。
- SQLの本文と検証SQLには値を埋め込まない。値は `\set` 行だけに入り、名前はbase64で渡す（psqlの引用規則に依存しないため）。
- 取込元の `users.json` は取込後に削除、または暗号化して保管する（運用手順の範囲）。

## 検証の状況

- Python（`tests/owner-sql`）: 166件合格（既存127件＋新規39件）、skipなし。合成データのみを使用。
- 使い捨てPostgreSQL 17（Docker、pgvectorなし。0001の `vector` 列だけを `bytea` に置換した作業コピー。TDEなし）: migration 0001〜0021を順に適用。合成のワークスペース・既存の現行行を用意し、dry（ROLLBACKで0件に戻る）→ apply（3件挿入）→ 再apply（0件挿入）→ 保存値（NULL、引用符・バックスラッシュを含む名前）を確認。team不一致では事前検査で中止し、行は変わらなかった。
- `cargo check --offline --locked --workspace --all-targets`: 成功（warningなし）。`archive-adapters` の一部の再ビルドを含む。
- 未実施: 本番・WSLでの適用、TDE環境での確認、役ごとの列権限の検査（役が未配置）、Rust側のPostgreSQL試験（固定環境が必要）、実際の `users.json` の取込。
