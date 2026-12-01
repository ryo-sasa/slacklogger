# 公開計画の移行（承認行の計画SHA移行と予定表の入れ替え） 運用手順

非公開チャンネルを公開チャンネルと同じ経路で収集するため、凍結計画に対象を加えるときの手順。
ID・チャンネル名・UUID・秘密値・接続文字列は記載しない。値は実行時に確認する。

状態: 手順と生成ツールを作成し、合成データで検証した。本番には未適用。本番での各段階は利用者の承認を取ってから行う。

## 0. 前提と禁止事項

- 計画を変えると、次の2つが変わる。
  1. 承認行（`public_collection_target_admissions`）の `collection_plan_sha256`。承認行は guard トリガーで変更と削除を拒否するため、所有者が1トランザクションの中だけで移す（後述 5.2）。
  2. 予定表の識別（`schedule_sha256`）。全対象の束縛と窓から計算されるため、予定表の行を所有者が削除し、新しい行を入れる。
- 予定表の保留・停止の状態（blocked、complete、failures、保留窓）は引き継ぐ。既定値へ戻すと blocked が解除され、`--retry-blocked` と同じ効果になるため、この手順では行わない。
- 既存140件の `bootstrap_start` / `observation_start` / `backfill` と `enabled` は、現行の窓と完全一致させる（生成ツールが検査し、不一致なら中止する）。
- 非公開10件は、最初は無効（`collection_targets.enabled=false`、窓の `enabled=false`）で入れる。有効化は別段階（6章）。
- 本手順は、本番の稼働バンドル（`237a824237f7` の系統）をそのまま使う。バンドルの作り直しや新しいマイグレーションは不要（0023は作らない）。
- 禁止: 承認なしの停止・起動・SQL 実行、`--retry-blocked` の付与、本番への新しいマイグレーション適用、Slack への接続。
- 証拠の種別ラベルは private_registration を公開にも流用した（公開13件の追加、2026-11-05。値は所有者が与えたもので未検証）。

## 1. 承認が必要な判断（着手前）

1. 非公開10件の対応情報（チャンネル UUID と `mapping_evidence_hash`）。既存の対応証跡の式は公開用の履歴に依存するため、非公開の分は別の作り方が必要（未決）。
2. 非公開10件の窓（既定案は公開と同じ: 開始 `1710918000.000000`、観測 `1789887600.000000`、過去ログ 同じ窓）。
3. 承認（非公開10件の承認入力: 所有者の承認記録）。有効期限は7日以内。
4. 非公開の設定を切替と同時に有効にするか（推奨: 有効にする。ただし有効化は承認後）。
5. 保留（blocked）の扱い（推奨: 引き継ぐ。解除する場合は別途 `--retry-blocked` の承認）。
6. 0022（非公開の方針）が本番に適用済みか。`_sqlx_migrations` で version 22 が success であることを所有者が確認する。稼働バンドルは `channel_kind_admitted` を参照して観測を続けているため適用済みの可能性が高いが、この作業では本番を読んでいない。
7. 承認行の期限（現在 2026-10-28 19:40 JST まで）より前に切り替える。期限後に切り替える場合は、先に承認行の更新を行い、更新の入力も新しい計画のSHAで作る。

## 2. 生成（オフライン・所有者専用の0700ディレクトリ）

入力はすべて絶対パスと SHA-256 で固定する（リポジトリ内は拒否）。ツールは DB・Slack・ネットワークに接続せず、SQL も実行しない。

```
python3 -I scripts/generate_plan_migration.py forward \
  --out-dir <所有者0700の既存ディレクトリ> \
  --old-plan <現行計画(140)> --old-plan-sha256 <SHA> \
  --old-windows <現行 windows(v7)> --old-windows-sha256 <SHA> \
  --old-schedule-export <予定表の書き出し(4章)> --old-schedule-export-sha256 <SHA> \
  --old-metadata <既存140件の metadata> --old-metadata-sha256 <SHA> \
  --private-map <非公開10件の対応情報> --private-map-sha256 <SHA> \
  --private-metadata <非公開10件の metadata> --private-metadata-sha256 <SHA> \
  --private-admission-facts <承認入力> --private-admission-facts-sha256 <SHA> \
  --private-bootstrap-start <TS> --private-observation-start <TS> \
  --private-backfill-oldest <TS> --private-backfill-latest <TS> \
  --private-policy enable --checked-at <RFC3339 UTC> --now <RFC3339 UTC> --now-ts <Slack TS>
```

- 標準出力は件数だけ（既存 140、追加 10）。
- 生成物（すべて 0600、既存は上書きしない）:
  - `public-collection-plan-v2.json`（計画 150件）、`public-collector-windows-v8.json`（窓 150件、非公開は `enabled=false`）
  - `cutover-dry.sql` / `cutover-apply.sql`（1トランザクション。`cutover-dry.sql` は最後に ROLLBACK）
  - `pm-*.sql`、`pm-params.csv`、`pm-rebind.csv`、`pm-schedule-state.csv`、`pm-admissions.csv`、`body.sql`、`verify.sql`、`stage_*.csv`（既存の登録生成器の出力）
  - `plan-migration-receipt.safe.json`（件数と SHA のみ）
- 生成時に検査すること（失敗すると出力は作られない）: 既存140件の束縛が変わっていない、窓が完全一致、共通設定が変わらない、非公開の窓が無効、予定表の書き出しのレプリカ識別が一致、保留の状態の構造、承認入力の期限と計画のSHA、SQL の許可文のみ（静的検査）。

## 3. 予定表の現行の状態を集める前に確認する（読み取りのみ）

- 現行の計画 SHA、windows SHA、稼働バンドル、drop-in の `ExecStart` を控える。
- 収集の状態を確認する: 要約行の `enabled_targets`、`blocked_lanes_total`、`failed_lanes_total`、`pending_lanes_total`。

## 4. バックアップと書き出し（所有者、0600）

1. 次の表の `pg_dump` を取る（リポジトリ外、0600）: `public_collection_target_admissions`、`collection_targets`、`channels`、`workspace_directory_targets`、`public_collector_schedule`、`private_channel_policies`。全体のバックアップも従来どおり取る。
2. 予定表の行を書き出す（読み取りのみ。出力は0600のファイル）:

```sql
SELECT json_build_object('schedule_sha256', schedule_sha256, 'source_team_id', source_team_id,
  'state_json', state_json, 'state_md5', md5(state_json::text))::text
FROM public_collector_schedule WHERE workspace_id = '<ワークスペースID>';
```

3. 現行の drop-in と unit の複製を取る（ロールバック用）。

## 5. 本番適用（承認後。停止を伴う）

5.1 リハーサル（必須）: 本番の複製ではなく、同じバックアップを隔離のテスト DB に戻し、`cutover-dry.sql` と `cutover-apply.sql` を実行する。WSL の隔離テスト DB（55432）でも可（10章の試験を参照）。

5.2 停止（承認）: 収集を止める（`systemctl stop slacklogger-k22-public-collector`）。停止していることは SQL の事前検査が確かめる（予定表の鍵を取れること）。

5.3 ドライラン: `cutover-dry.sql` を、生成ディレクトリで `psql -v ON_ERROR_STOP=1 -f cutover-dry.sql` として実行し、終了コード 0 を確認する。最後の ROLLBACK で全体を破棄する。

5.4 適用（承認）: `cutover-apply.sql` を同じ方法で実行する（COMMIT）。1トランザクションの中で次を行う。
- 非公開の設定を有効にする（`private_channel_policies`、`policy_mode=enable` の場合）。
- 非公開10件のチャンネルと対象を、無効の状態で入れる（既存の登録生成器の本体と検証）。
- 承認行の計画SHAを140件移す。guard トリガーは、この1つの DO ブロックの中だけ無効化し、同じブロック内で有効に戻し、戻ったことを確かめる。例外が出れば全体が巻き戻る。
- 非公開10件の承認行を入れる（承認入力の期限と計画SHAを検査）。
- 予定表の旧い行を削除し（旧い識別と内容の md5 が一致する行だけ）、保留の状態を引き継いだ新しい行を入れる。
- 最終確認（SELECT のみ）が一致しなければ中止する。

5.5 配置: `public-collection-plan-v2.json` と `public-collector-windows-v8.json` を `/home/slackdev/.config/slacklogger/public/` に 0600 で置く。既存の v7 と計画 bc73 は消さない。drop-in（例: `33-plan-v2-windows-v8.conf`）で `ExecStart` の `--plan` / `--plan-sha256` / `--windows` / `--windows-sha256` だけを新しい値にし、バンドルは変えない。`systemctl daemon-reload`。

5.6 起動（承認）: `systemctl start slacklogger-k22-public-collector`。

## 6. 確認項目（適用直後）

- SQL（読み取り）: 承認行 150 件（新しい計画SHA）、旧い計画SHAの承認行 0 件、ガードのトリガーの状態が `O`、非公開チャンネル 10 件、予定表の行 1 件（新しい識別）、非公開の設定（有効化した場合のみ）。
- 収集の要約行（最初のラウンド）: `targets=150`、`enabled_targets=140`、`failed=0`、`blocked_lanes_total` は適用前の値のまま。
- ログに `admission rejected`、識別の不一致、予定表の検査の失敗が無いこと。
- 保留窓（pending）は、継続の間隔（900秒）の後に再開すること。

## 7. ロールバック

- 適用前（ドライラン中、または COMMIT 前）: 自動で ROLLBACK される。
- 適用後・新しい収集を動かす前: `backward` で旧い計画と窓への巻き戻し用 SQL を作る（予定表の書き出しは適用後の行）。`rollback-dry.sql` → `rollback-apply.sql`。非公開の設定は `--retire-private-policy disable` で無効にできる（0022 の降格を伴う）。drop-in を削除し、`daemon-reload`、旧い unit で起動する。
  - 生成コマンド: `python3 -I scripts/generate_plan_migration.py backward --out-dir <0700> --current-plan <v2> --current-plan-sha256 <SHA> --current-windows <v8> --current-windows-sha256 <SHA> --current-schedule-export <書き出し> --current-schedule-export-sha256 <SHA> --target-plan <現行計画> --target-plan-sha256 <SHA> --target-windows <v7> --target-windows-sha256 <SHA> --retire-private-policy disable --now-ts <Slack TS>`
- 新しい収集を動かした後: 予定表を書き出し直してから、同じ `backward` で巻き戻す（保留窓の進みを反映するため）。
- 承認行は削除できない（guard の仕様）。巻き戻すと非公開の承認行は残るが、計画SHAが一致しないため使われない。

## 8. 所要時間（見込み）

- 停止から起動まで: 数分（SQL は秒単位。確認を含めて5分程度）。
- 最初のラウンドは約60秒後。継続中の保留窓は、継続の間隔（900秒）の後に再開する。

## 9. 段階2（別承認。本書の範囲外）

非公開10件を有効にするには、次の順に承認を取る。予定表は作り直さない（`enabled` は予定表の識別に含まれない）。
1. 承認行の鮮度（必要なら更新）。
2. 所有者による `collection_targets` の有効化（10件）。
3. directory の設定に10件を加え、directory を実行して採用させる（directory は既に有効な対象だけを採用する）。
4. 窓の drop-in で10件の `enabled` を true にし、収集を再起動する（v9）。

## 10. 検証の記録

- 生成ツールと試験: `tests/plan-migration/`（合成データ。39件: 単体32件、PostgreSQL 17 の end-to-end 7件）。end-to-end は使い捨ての DB で、移行の全段階、ガードの維持、予定表の保留の引き継ぎ、ロールバックを確認する。変異（手順の一部を外す、数値を変える）は、それぞれ期待する例外で止まることを確認する。
- Rust の試験 `schedule_identity_golden_matches_the_offline_replica` は、生成ツールの識別計算と同じ値になることを確認する（言語間の一致）。
- 現行の計画（140件）と窓 v7 は、生成ツールの検証を通る（読み取りのみ。識別は `d74ecb73…`）。
