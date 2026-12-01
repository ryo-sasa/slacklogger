# 読み取り専用の DB のロール（slacklogger_readonly）

本番 DB を読むだけの作業（診断、通知、件数・区分・時刻の調査）が使う PostgreSQL のロール。定義は `scripts/ops/readonly-role/` にある。

| ファイル | 内容 |
| --- | --- |
| `columns.json` | 読める表と列、読めない表と列 |
| `render.py` | `apply`・`check`・`remove` の SQL を標準出力に書く。DB には接続しない |
| `apply.sql` | 作成と、一覧に合わせた付け直し |
| `check.sql` | 権限の検査 |
| `remove.sql` | 戻し |

試験は `python3 -B -m unittest discover -s tests/readonly-role`（使い捨ての PostgreSQL 17、合成データだけ）。

## 1. 守れることと守れないこと

このロールは、読むつもりの作業で間違えて書くことと、本文や秘密を読むことを防ぐ。悪意のある操作は止められない。07PC の slackdev は、収集の書ける接続（`public-collector.env`）と所有者の接続の設定を読める。`pg_hba.conf` のローカルソケットが `trust` の間は、`postgres` にもパスワードなしで接続できる。

書き込みを止めているのは権限が無いこと。`default_transaction_read_only` は本人が SET で外せる。

このロールでも次のことはできる。

- `statement_timeout` などの時間の制限を SET で外す。`temp_file_limit`（256MB）は外せない。
- `ALTER ROLE` で自分の設定を消し、自分にパスワードを付ける。PostgreSQL はこれを止められない。パスワードを付けると TCP からも接続できる。権限の検査で見つかり、`apply` で戻る。
- `ALTER DEFAULT PRIVILEGES` で自分の既定の権限の行を作る。このロールは表を作れないので、効果は無い。
- アプリが使う advisory lock を取る。取ったままにすると、ログイン、参加情報の同期、収集の保存が待たされる。
- 重い問い合わせで CPU とメモリを使う。
- 表と列の名前、関数の定義などのカタログを読む。
- Slack の channel ID、file ID、投稿の ts を読む。`state_json` と `checkpoint_key` の列も読め、`state_json` には Slack の ID が入る。Slack の ID を出力・記録しない決まりは、このロールで読んだ結果にも当てはまる。

## 2. ロールの定義

- 属性: LOGIN。superuser、CREATEROLE、CREATEDB、REPLICATION、BYPASSRLS、INHERIT は無し。他のロールに所属しない。接続は 3 まで。パスワードは無し。
- 接続したときの設定: `default_transaction_read_only=on`、`statement_timeout=60s`、`idle_in_transaction_session_timeout=60s`、`lock_timeout=2s`、`temp_file_limit=256MB`。
- 権限: `slacklogger_k22` の CONNECT、`public` スキーマの USAGE、`columns.json` の列の SELECT。TEMP と CREATE は無い。
- 本番の表に RLS と view は無い。
- 後から増える表と列は読めない。新しい表への既定の権限（`ALTER DEFAULT PRIVILEGES`）は `slacklogger_app` にだけ付いていて、このロールには付けない。

`apply` は、次の PUBLIC の権限も外す。**全ロールに効く。** 外さないと、このロールは `default_transaction_read_only` を外した後に書き込める。

| 外す権限 | 外さない場合に起きること |
| --- | --- |
| データベース `postgres` と `template1` の CONNECT・TEMP | `postgres` に接続して TEMP の表と large object を作れる。`template1` に作った large object は、後から作るデータベースに写る |
| `slacklogger_k22` の `lo_creat`・`lo_create`・`lo_from_bytea` の EXECUTE | 表の権限なしで large object を作り、ディスクを埋められる |

SlackLogger の接続先は `slacklogger_k22` だけで、large object は使っていない。superuser はどちらの変更の影響も受けない。暗号化ダンプの取得は変わらない。復元の照合は `--no-owner --no-privileges` で復元するので、このロールが無くても通る。

## 3. 読める範囲

読める表は 32、読めない表は 24。列を指定して読む。読めない列がある表では `SELECT *` が失敗する。

| 表 | 読める列 | 読めない列 |
| --- | --- | --- |
| `_sqlx_migrations` | すべて | なし |
| `workspaces` | `id`、`state`、`policy_generation`、`created_at` | `slack_team_id`、`display_name` |
| `channels` | `id`、`workspace_id`、`slack_channel_id`、`kind`、`archived`、`collected`、`created_at` | `name` |
| `collection_targets` | すべて | なし |
| `private_channel_policies` | すべて | なし |
| `public_collection_target_admissions` | `workspace_id`、`channel_id`、`slack_channel_id`、`mapping_evidence_hash`、`collection_plan_sha256`、`ordinary_public`、`collector_member`、`checked_at`、`fresh_until`、`lock_guard`、`channel_kind` | `slack_team_id` |
| `public_collector_schedule` | `workspace_id`、`schedule_sha256`、`state_json`、`updated_at` | `source_team_id` |
| `collector_channel_state` | `workspace_id`、`channel_id`、`fence_epoch`、`state_version`、`state_json`、`created_at`、`updated_at` | `source_team_id`、`source_channel_id` |
| `slack_method_budget` | `workspace_id`、`method`、`next_allowed_at`、`blocked` | `source_team_id` |
| `messages` | `id`、`workspace_id`、`channel_id`、`source_ts`、`source_ts_micros`、`thread_root_ts`、`body_format`、`subtype`、`state`、`content_version`、`source_version_micros`、`created_at`、`observed_at`、`updated_at` | `source_team_id`、`source_channel_id`、`author_slack_user_id`、`body_text`、`content_hash` |
| `message_revisions` | `id`、`message_id`、`content_version`、`source_version_micros`、`observed_at`、`expires_at` | `body_text`、`content_hash` |
| `deletion_tombstones` | すべて | なし |
| `event_inbox` | `id`、`workspace_id`、`source_kind`、`source_ts`、`state`、`outcome`、`attempts`、`received_at`、`processed_at`、`expires_at`、`payload_purged_at` | `event_id`、`source_channel_id`、`payload` |
| `files` | `id`、`workspace_id`、`slack_file_id`、`mime_type`、`size_bytes`、`object_ref`、`crypto_format`、`key_version`、`state`、`created_at`、`updated_at` | `name`、`checksum` |
| `message_files` | すべて | なし |
| `message_unresolved_files` | `id`、`message_id`、`slack_file_id`、`mime_type`、`size_bytes`、`reason`、`record_index`、`attachment_index`、`parser_revision`、`availability`（0025 の後） | `name`、`source_file_sha256` |
| `file_object_retirements` | すべて | なし |
| `ingest_checkpoints` | `workspace_id`、`channel_id`、`checkpoint_key`、`committed_boundary`、`state`、`updated_at` | `next_cursor` |
| `import_page_reports` | `id`、`workspace_id`、`channel_id`、`checkpoint_key`、`source_kind`、`parser_revision`、`observed_at`、`first_source_ts`、`last_source_ts`、`records_seen`、`events_emitted`、`records_held`、`held_by_reason`、`complete`、`partial`、`created_at`、`records_with_unresolved_attachments`、`attachments_unresolved` | `source_file_sha256`、`source_name`、`next_cursor`、`event_ids` |
| `import_held_records` | `report_id`、`record_index`、`reason` | `event_id` |
| `import_unresolved_attachments` | `report_id`、`record_index`、`attachment_index`、`reason` | `event_id` |
| `import_scopes` | `id`、`workspace_id`、`channel_id`、`scope_key`、`request_kind`、`oldest_ts`、`oldest_ts_micros`、`latest_ts`、`latest_ts_micros`、`root_ts`、`root_ts_micros`、`enumeration_complete`、`source_limited`、`parser_partial`、`uncertain_count`、`unavailable_threads`、`coverage_state`、`updated_at` | `team_id`、`source_channel_id` |
| `import_scope_links` | すべて | なし |
| `import_scope_pages` | `scope_id`、`report_id`、`enumeration_complete`、`source_limited`、`parser_partial`、`applied`、`duplicate`、`stale`、`tombstoned`、`uncertain`、`committed_at` | `source_cursor`、`next_cursor` |
| `import_scope_failures` | すべて | なし |
| `import_thread_roots` | すべて | なし |
| `membership_sync_state` | `workspace_id`、`channel_id`、`revision`、`enabled`、`freshness_seconds`、`interval_seconds`、`fence`、`run_id`、`observed_at`、`fresh_until`、`lease_expires_at`、`next_attempt_at`、`blocked`、`failure_count`、`last_failure_code`、`last_failure_at`、`last_completed_run_id`、`last_completed_revision`、`last_completed_fence`、`last_completed_at`、`last_completed_observed_at`、`last_completed_fresh_until`、`last_completed_pages`、`last_completed_active`、`last_completed_inactive`、`created_at`、`configured_at` | `source_team_id`、`source_channel_id`、`scope_json`、`scope_digest`、`last_completed_scope_digest` |
| `memberships` | `workspace_id`、`channel_id`、`state`、`checked_at`、`fresh_until`、`generation`、`source` | `slack_user_id` |
| `workspace_directory_state` | `workspace_id`、`channel_id`、`enabled`、`active`、`observed_at`、`fresh_until`、`freshness_seconds`、`interval_seconds`、`membership_auto_disabled_revision`、`revision`、`account_evidence_complete` | `source_team_id`、`source_channel_id`、`account_evidence_digest` |
| `workspace_directory_accounts` | `workspace_id`、`eligible`、`observed_at`、`fresh_until`、`account_kind`、`directory_revision` | `slack_user_id`、`source_team_id`、`identity_link_id`、`principal_id` |
| `workspace_directory_schedule` | `workspace_id`、`channel_id`、`next_attempt_at`、`blocked` | `source_team_id`、`source_channel_id` |
| `workspace_directory_targets` | `workspace_id`、`channel_id`、`enabled`、`membership_auto_disabled_revision` | `source_team_id`、`source_channel_id` |

読めない表:

- ログインと利用者: `sessions`、`identity_links`、`slack_identity_links`、`browser_login_policies`、`principals`、`slack_users`、`legacy_user_profiles`、`channel_grants`
- 診断と過去の調査で使っていない表: `jobs`、`embeddings`、`embedding_models`、`file_object_uuid_allocations`、`file_object_uuid_registry`、`import_conversion_reports`・`_rows`・`_observations`、`ingestion_ledger_database_identity`・`_batches`・`_units`・`_observations`・`_attempts`・`_receipts`・`_failures`・`_checkpoints`

添付の保存の移行`attachment_storage`を当てた DB では、`files.unavailable_reason` と、`file_objects` の `content_sha256`・`object_sha256` 以外の列も読める。`file_access_log` は読めない。当てた後に `apply` をもう一度流すまでは、これらは読めない。

収集の移行`message_detached_files`を当てた DB では、`message_detached_files`のすべての列も読める。編集で投稿から外れた添付の紐づけの表で、ID と時刻だけを持つ。当てた後に`apply`をもう一度流すまでは読めない。この表を当てると、権限の検査の読める表と列は 1 表と 4 列増える。

移行 0026 を当てた DB では、`message_reactions`の`message_id`・`kinds`（絵文字の種類の数）・`source`・`observed_at`も読める。絵文字の名前と付けた人が入る`reactions`の列は読めない。当てた後に`apply`をもう一度流すまでは読めない。

本文の列は読めない。`scripts/ops/collection_audit.sql` の §8「本文なし（visible かつ body 空）」は、このロールでは `-` になる。この件数が要るときは、利用者に確認してから所有者の接続で数える。

添付の日次取得（`wsl_make_worklist.py`）は、ファイル名と投稿者の ID を使うので、このロールに切り替えない。

## 4. 接続の方法

パスワードは作らない。UNIX ソケットで接続する。ソケットのディレクトリは slackdev と root だけが入れる。パスワードが無いので、`127.0.0.1` の TCP からは接続できない。パスワードを 0600 のファイルに置いても、そのファイルは slackdev が読めるので、防げる操作は増えない。

`pg_hba.conf` がどちらの状態でも、接続の設定は同じで通る。

| `pg_hba.conf` のローカルソケット | このロールの認証 |
| --- | --- |
| `trust` | パスワードなしで通る |
| peer と対応付け | OS の利用者 slackdev をこのロールに対応づける |

接続先は 07PC の `~/.config/slacklogger/readonly/pg_service.conf`（ディレクトリ 0700、ファイル 0600）に書く。秘密は入らない。

```ini
[slacklogger_readonly]
host=/srv/slacklogger/k22/socket
port=55434
dbname=slacklogger_k22
user=slacklogger_readonly
```

読むとき:

```bash
ssh slacklogger-wsl 'PGSERVICEFILE=~/.config/slacklogger/readonly/pg_service.conf psql service=slacklogger_readonly -X -c "BEGIN READ ONLY; SELECT count(*) FROM messages; ROLLBACK;"'
```

`pg_hba.conf` を書き換えるときは、このロールの peer の行と対応付けを残す。無いと診断の DB の項目が「不明」になる。

### 診断

`scripts/ops/slacklogger_health.py` は、DB をこの接続だけで読む。接続を確かめてから問い合わせる。

| 状態 | `db.readonly` | DB のほかの項目 |
| --- | --- | --- |
| 設定のファイルが無い、接続できない | WARN | 不明 |
| ロールが違う、管理の属性か所属がある | WARN | 不明 |
| 書き込み・作成の権限がある、`default_transaction_read_only` が on でない | WARN | 読む |
| 想定どおり | OK | 読む |

どの場合も、書ける接続は使わない。通知は「不明」を送らないので、接続の異常は `db.readonly` の WARN で届く。

## 5. 本番の手順

承認が要る操作は A〜D に分ける。それぞれ利用者の承認を得て、文言を `.local-notes/handoff.md` に記録する。NixOS のこのリポジトリで実行する。

以下では、superuser の接続を次の形で使う。

```bash
SU='/srv/slacklogger/lab/postgres17/bin/psql "host=/srv/slacklogger/k22/socket port=55434 user=postgres dbname=slacklogger_k22" -X -q'
```

### 5.0 事前の確認（読み取りだけ）

診断を 1 回実行して結果を控える。次に、カタログを今の読み取りの方法（収集の接続と `BEGIN READ ONLY`）で読む。

```bash
ssh slacklogger-wsl 'U=$(grep "^DATABASE_URL=" ~/.config/slacklogger/public/public-collector.env | cut -d= -f2-); psql "$U" -X -q -A -v ON_ERROR_STOP=1 -f -' <<'SQL'
BEGIN READ ONLY;
SELECT count(*) AS role_exists FROM pg_roles WHERE rolname = 'slacklogger_readonly';
SELECT has_database_privilege('public', 'postgres', 'CONNECT') AS pg_connect,
       has_database_privilege('public', 'postgres', 'TEMPORARY') AS pg_temp,
       has_database_privilege('public', 'template1', 'CONNECT') AS t1_connect,
       has_function_privilege('public', 'pg_catalog.lo_create(oid)', 'EXECUTE') AS lo_create;
SELECT count(*) AS large_objects FROM pg_largeobject_metadata;
SELECT a.datname, count(*) FROM pg_stat_activity a JOIN pg_roles r ON r.rolname = a.usename
WHERE a.datname IN ('postgres', 'template1') AND NOT r.rolsuper GROUP BY 1;
ROLLBACK;
SQL
```

進める条件: `role_exists` が 0、4 つの権限がすべて `t`、`large_objects` が 0、最後の問い合わせが 0 行。違う場合は止める。`remove.sql` はこの状態に戻すように書いてある。

### 5.1 承認 A: 確認のみの実行

superuser で接続し、トランザクションの中でロールと権限を作り、検査して ROLLBACK する。本番の状態は変わらない。表の権限を変える間、ロックの待ちは 5 秒で打ち切る。

```bash
# pg_hba（読むだけ）。local がこのロールを trust か peer で通し、127.0.0.1/32 が scram-sha-256 であること
ssh slacklogger-wsl "$SU -c 'BEGIN READ ONLY' -c 'SELECT type, database, user_name, address, auth_method FROM pg_hba_file_rules ORDER BY rule_number' -c ROLLBACK"
python3 -B scripts/ops/readonly-role/render.py apply | ssh slacklogger-wsl "$SU -f -"
```

期待する出力は `readonly role check ok: readable_tables=32 readable_columns=255` と `readonly role apply: rolled back (check only)`。件数は、`message_detached_files`と`attachment_storage`の移行をどちらも当てる前の値。`readonly role check failed` が出たら、続きの列挙を読んで止める。

### 5.2 承認 B: ロールの作成と権限の変更

```bash
python3 -B scripts/ops/readonly-role/render.py apply | ssh slacklogger-wsl "$SU -v apply=1 -f -"
python3 -B scripts/ops/readonly-role/render.py check | ssh slacklogger-wsl "$SU -f -"
```

1 本目は `readonly role apply: committed`、2 本目は `readonly role check ok` が出る。superuser で流す検査は、パスワードが無いことも確かめる。

続けて、診断を実行して 5.0 の結果と比べる（収集、Web、参加情報が変わらないこと）。10 分ほど後に、次が 0 であることを確かめる。

```bash
ssh slacklogger-wsl "journalctl -u slacklogger-k22-postgres --since '-15 min' --no-pager | grep -c 'permission denied for database'"
```

サービスの再起動は要らない。

### 5.3 承認 C: 接続の設定を 07PC に置く

```bash
ssh slacklogger-wsl 'umask 077; mkdir -p ~/.config/slacklogger/readonly && cat > ~/.config/slacklogger/readonly/pg_service.conf' <<'EOF'
[slacklogger_readonly]
host=/srv/slacklogger/k22/socket
port=55434
dbname=slacklogger_k22
user=slacklogger_readonly
EOF
```

確かめる（読み取りだけ。本番で書き込みは試さない。書き込みの権限が無いことは検査で見る）。

```bash
RO='PGSERVICEFILE=~/.config/slacklogger/readonly/pg_service.conf psql service=slacklogger_readonly -X -q -w'
ssh slacklogger-wsl "$RO -c 'SELECT current_user, session_user'"
python3 -B scripts/ops/readonly-role/render.py check | ssh slacklogger-wsl "$RO -f -"
ssh slacklogger-wsl "$RO -c 'SELECT body_text FROM messages LIMIT 0'"          # permission denied になる
ssh slacklogger-wsl 'psql "host=127.0.0.1 port=55434 user=slacklogger_readonly dbname=slacklogger_k22" -w -X -c "SELECT 1"'   # 認証に失敗する
```

main に取り込む前の診断を、ブランチの作業ツリーから実行する。`db.readonly` が OK で、ほかの DB の項目が 5.0 の結果と同じ区分であることを確かめる。

### 5.4 承認 D: 診断の切り替え

NixOS の通知（`slacklogger-notify.timer`）は `~/src/slacklogger` の作業ツリーの診断を直接実行する。**main に取り込んだ時点で切り替わるので、5.3 の確認が済むまで取り込まない。** 取り込みの前にロールが無いと、DB の項目がすべて「不明」になる。

1. このブランチを main に取り込み、`~/src/slacklogger` を更新する。作業ツリーのほかの未コミットの変更は残す。
2. `python3 -B scripts/ops/slacklogger_health.py` と `python3 -B scripts/ops/slacklogger_notify.py --dry-run` を実行する。
3. 次の timer の回の後、`journalctl --user -u slacklogger-notify.service -n 20` を確かめる。

### 5.5 切り替えの後に直す文書

`AGENTS.md` の「本番の読み取り（状態・journal・件数の確認、`BEGIN READ ONLY; … ROLLBACK;`で囲んだDBの読み取り、Slackの読み取り系API）は行ってよい。」の行を、次に置き換える。

> - 本番の読み取り（状態・journal・件数の確認、DBの読み取り、Slackの読み取り系API）は行ってよい。本番のDBの読み取りは、読み取り専用のロール`slacklogger_readonly`で行い、`BEGIN READ ONLY; … ROLLBACK;`で囲む（接続は07PCで`PGSERVICEFILE=~/.config/slacklogger/readonly/pg_service.conf psql service=slacklogger_readonly`。`docs/ops/readonly-db-role.md`）。このロールで読めない表や列が要る読み取りは、収集や所有者の接続に切り替えず、利用者に確認する。このロールは書き間違いを防ぐためのもので、slackdevは書ける接続も使える。

`.local-notes/CURRENT.md` の「DB は `BEGIN READ ONLY; … ROLLBACK;` で読む（接続は書ける接続）。」の行も同じ内容に直す。読み取りの調査を委譲するときは、この接続を渡す。

## 6. 権限の検査

```bash
python3 -B scripts/ops/readonly-role/render.py check | ssh slacklogger-wsl 'PGSERVICEFILE=~/.config/slacklogger/readonly/pg_service.conf psql service=slacklogger_readonly -X -q -w -f -'
```

読み取りだけで、承認は要らない。パスワードが付いていないことまで見るには、superuser の接続で流す。違いがあると `readonly role check failed:` の後に、違う項目と表・列・関数の名前が出る。見るもの:

- 属性、所属、接続の上限、接続したときの設定、パスワード（superuser のときだけ）
- どのデータベースにも CREATE・TEMP が無く、接続できるのは `slacklogger_k22` だけ。どのスキーマにも CREATE が無い
- どの表・列にも書き込みの権限が無く、sequence の権限が無い
- 読める列が `columns.json` と完全に一致する
- SECURITY DEFINER の関数、large object の作成、サーバーのファイルを読む関数を実行できない
- 持ち物と、既定の権限の行が無い

migration や権限の変更を本番に当てた後と、診断の `db.readonly` が WARN のときに実行する。

## 7. 表や列が増えたとき

migration で表や列が増えると、このロールからは読めない。`tests/readonly-role` は、`columns.json` に書いていない表と列があると失敗するので、migration と一緒に `readable` か `hidden_columns`・`hidden_tables` に書く。読めるようにする場合は、本番に migration を当てた後に `apply` を流す（5.1 と 5.2。承認が要る）。

`apply` は何度流してもよい。ロールの権限と設定を一覧に合わせ直し、一覧に無い列の権限は外れる。ほかのロールや PUBLIC に付けた権限は直さないので、検査で見つかったら原因を確かめる。

## 8. 戻し

先に診断を戻す。ロールを先に消すと、診断の DB の項目が「不明」になり、`db.readonly` の WARN が通知される。

1. 診断を戻す（承認が要る）: main で「診断の接続を読み取り専用に変更」のコミットを `git revert` し、`~/src/slacklogger` を更新する。診断は収集の接続と `BEGIN READ ONLY` の読み方に戻る。
2. ロールを消す（承認が要る）:

   ```bash
   python3 -B scripts/ops/readonly-role/render.py remove | ssh slacklogger-wsl "$SU -f -"              # 確認のみ
   python3 -B scripts/ops/readonly-role/render.py remove | ssh slacklogger-wsl "$SU -v apply=1 -f -"
   ```

   ロールを消し、外した PUBLIC の権限を付け直す。接続中のセッションがあっても消え、そのセッションは表を読めなくなる。ロールに持ち物があると中止する。
3. 接続の設定を消す（承認が要る）: `ssh slacklogger-wsl 'rm ~/.config/slacklogger/readonly/pg_service.conf'`
4. `AGENTS.md` と `CURRENT.md` の読み取りの行を戻す。

## 9. 別のサーバーへ復元するとき

`pg_dump` に入るのは `slacklogger_k22` の中の表・列・関数の権限で、ロールとデータベースの権限は入らない。権限も戻す復元では、ほかのロールと同じく、このロールを先に作る。復元の後に `apply` と `check` を流す。
