# 公開チャンネル admission の更新 運用手順

収集許可（admission）の期限の見方、手動での延長、期限切れ後の復旧の手順。

- 通常の延長は、WSL の自動延長（user timer `slacklogger-admission-renew.timer`）が行う。仕組み・止め方・再配置は `docs/ops/admission-auto-renew.md`。
- この手順を使うのは、自動延長が止まっている・失敗した・期限切れの行がある（自動延長は `expired_present` で止まる）とき。
- 現在の期限と timer の状態は `.local-notes/CURRENT.md`（Git 管理外）を見る。個別の実績は `.local-notes/handoff.md`（Git 管理外）。
- ID・チャンネル名・UUID・秘密値・接続文字列は書かない。値は実行時に確認する。

## 0. 前提

- admission は「収集対象チャンネルの収集許可」。`public_collection_target_admissions` の `checked_at` / `fresh_until` で鮮度を管理する。公開・非公開の両方の対象に行がある（`channel_kind`）。
- 延長は owner 権限の UPDATE でしか行えない。collector / app ロールには `checked_at` / `fresh_until` の UPDATE 権限が無い（`migrations/0018`、`crates/archive-adapters/src/public_worker_admission.rs` の `update_columns` は `lock_guard` のみ）。
- 延長は DB を変える作業。利用者の承認（実 Slack への接続、DB の更新、バックアップ）を得てから行う。生成と検査はオフラインで行える。
- 本番の操作は 1 つの担当だけが行う。承認は利用者の回答の文言をそのまま記録する。

## 1. 期限切れ時の影響（コードの根拠）

- `apps/slacklogger/src/public_collector_runtime.rs` の `validate_target` は、各ターン（各チャンネルの各窓）の前に `fresh_until > clock_timestamp()` を含む条件を確認する。
- 偽になると `CliError::Config("public collector admission rejected")` → `AccessRevoked` → `TurnOutcome::TargetBlocked` となり、そのレーンが `blocked` として保存される。blocked のレーンは以後スケジュール対象から外れ、自動では戻らない。
- 影響は段階的。本番の窓（周期 4 時間）では各レーンの開始枠は 4 時間に 1 回のため、期限後は各チャンネルの次の開始枠で順に blocked になる（全体に及ぶまで最大約 4 時間）。
- 検知: 要約行（`slack-collect-public: round=... blocked=...`）の `blocked_lanes_total`、NixOS の診断の `db.admission` と `collector.lanes`。
- 復旧には `slack-collect-public --retry-blocked` が要る。起動時に予定表の `restart`（`apps/slacklogger/src/public_collector_schedule.rs`）が全レーンの `blocked` と `cursor_recovery_held` を一度だけ外し、収集の状態の保留も一度だけ外す（`retry_secondary_blocked`）。フラグなしで再起動しても blocked は残る。

## 2. 生成ツール（`scripts/renew_public_admission.py`）

- オフラインの生成ツール。標準ライブラリのみ。Slack・DB・psql・ネットワークに接続せず、生成した SQL も実行しない。
- 入力（各々 絶対パスと SHA-256 で固定。リポジトリ内は拒否）:
  - `--plan` / `--plan-sha256`: 現行の計画（PublicCollectionPlan v1）
  - `--targets` / `--targets-sha256`: `{"slack_channel_ids": [...]}`（1〜512件。現行の計画の全対象）
  - `--facts` / `--facts-sha256`: `{"version": 1, "collection_plan_sha256": ..., "channels": {"<ID>": {"ordinary_public": true, "collector_member": true}}}`。キーはこの3つだけ。
  - `--checked-at`（RFC3339 UTC、既定は現在時刻）: 未来不可。生成時点から6時間以内（`MAX_CHECK_AGE`。2026-10-15 の利用者承認による変更。元は1時間）。
  - `--fresh-until`（既定は現在+7日）: 現在から1時間以上7日以内。
  - `--out-dir`: 所有者専用 0700 の既存の絶対パス。リポジトリ外。
- 出力（新規作成のみ、0600）: `stage_renewals.csv`、`renewal-body.sql`、`renewal-verify.sql`、`renewal-dry.sql`（最後が `ROLLBACK;`）、`renewal-apply.sql`（最後が `COMMIT;`）、`renewal-receipt.safe.json`。
- 非公開（`channel_kind` = `private`）の行を含む場合は、ワークスペースの非公開チャンネル設定が有効であること（移行 0022 適用後）。無効なら事前検査で拒否される。
- SQL の変更範囲: `UPDATE ... SET checked_at, fresh_until` のみ。既存行だけが対象。INSERT / DELETE / binding 列（workspace、channel、team、Slack チャンネル、mapping evidence、plan SHA、`channel_kind`）と `ordinary_public` / `collector_member` は変えない。トリガーも binding の変更と DELETE を拒否する。
- 事前検査（dry の中。不一致で中止）: 件数、重複、フラグ、新しい `checked_at` / `fresh_until` の範囲、既存行の binding と `channels` / `collection_targets`（承認済み scope が messages）との一致、既存行より新しい時刻。
- 事後検査（verify）: 更新後の値、admission の件数、binding と他行のダイジェストが不変、関連表の件数が不変。
- 実行: `renewal-dry.sql`（ROLLBACK）→ 確認 → `renewal-apply.sql`（COMMIT）。psql は出力ディレクトリで実行する（`\copy` が相対パスの `stage_renewals.csv` を読むため）。
- 既知の不整合: 生成 SQL のヘッダは「失効済みの行は本SQLで延長できない」と書くが、事前検査は既存行の `fresh_until` が現在より前かどうかを見ていない。失効済みの行も延長できる可能性が高い。期限切れ後の延長は、dry-run の結果で確かめてから apply する。

## 3. facts（flags）の根拠

- 各対象に `conversations.info` を1回ずつ呼び（3 秒間隔）、次を確かめる（自動延長の `scripts/admission_auto_renew.py` の `judge` と同じ）。
  - `context_team_id` が計画の team と一致、`is_member` が true、`is_archived` / `is_shared` / `is_ext_shared` / `is_org_shared` が false
  - 公開: `is_channel` が true、`is_group` と `is_private` が false
  - 非公開: `is_channel` が true、`is_group` が false、`is_private` が true
  - facts の `channels` は対象の全件を含む。1件でも偽なら、延長せず利用者へ報告する。
- `--checked-at` には facts の取得を始めた時刻を使う。所要時間は 1 件あたり 3〜17 秒（2026-11-05 の実測は 170 件で約 49 分）。
- metadata の値を流用する方法は、`checked_at` が「今確認した」ことを意味しなくなるため使わない。
- 実 Slack への接続と、collector のトークン（`SLACKLOGGER_SLACK_TOKEN_FILE`。値は読まない）の利用は利用者の承認が要る。
- `conversations.info` は collector・directory・membership と同じトークン・同じ `slack_method_budget` を共有する。429 を受けたら待つ。
- 手動の facts 取得の道具はリポジトリにない。これまでは WSL の過去の作業場所（`~/admission-renew-<日付>/`）の道具を複写して使ってきた（要確認: 最新の場所と版）。自動延長の `--dry-run --ignore-window` は、facts の取得・生成・所有者 dry-run までを行い DB は変えないので、事前の確認に使える。

## 4. 監視（読み取りのみ）

NixOS から診断で見るのが簡単（`docs/ops/recovery-playbook.md`）。

```sh
python3 -B scripts/ops/slacklogger_health.py --only db.admission
```

WSL で直接見る場合は、読み取り専用のロール（`docs/ops/readonly-db-role.md`）で接続し、読み取り専用トランザクションを使う。

```sh
ssh slacklogger-wsl 'PGSERVICEFILE=~/.config/slacklogger/readonly/pg_service.conf PGCONNECT_TIMEOUT=10 psql service=slacklogger_readonly -X -A -F"|" -q -w' <<'SQL'
BEGIN READ ONLY;
SELECT count(*) AS n, count(*) FILTER (WHERE ordinary_public AND collector_member) AS flags_true,
  to_char(min(fresh_until) AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI') AS fresh_min_utc,
  to_char(min(fresh_until) AT TIME ZONE 'Asia/Tokyo', 'MM-DD HH24:MI') AS fresh_min_jst,
  round(extract(epoch FROM min(fresh_until) - clock_timestamp()) / 3600.0, 1) AS min_remaining_h,
  count(*) FILTER (WHERE fresh_until <= clock_timestamp()) AS expired
FROM public_collection_target_admissions;
COMMIT;
SQL
```

- `UTC` 表示と `Asia/Tokyo` 表示を混同しない。psql のセッションのタイムゾーンは JST の場合がある。
- `~/plan-migration-2026-10-24/tools/ro-psql.sh` は名前に反して書き込みのできる接続（`slacklogger_app`、read_only off）。使うときは必ず `BEGIN READ ONLY` で始める。
- 判定（診断と同じ）: `min_remaining_h` が 72 以下で警告（次回の延長を計画）、24 以下で本日中に延長、6 以下で緊急。`expired` が 0 より大きい場合は第6節。

## 5. 更新手順（承認後に実施）

経路は2つ。残りが 96 時間以内で期限切れの行が無ければ A、それ以外は B。

### A. 自動延長の経路で手動実行する（推奨）

自動延長と同じ検査（承認行・計画・予定表の識別の照合、全件の facts、所有者 dry-run、退避、apply、事後確認）を行う。残りが 96 時間より多いと `not_due` で何もしない（`--ignore-window` は `--dry-run` と一緒にだけ使える）。

1. 利用者の承認を得る（実 Slack への接続、DB の更新）。
2. WSL（slackdev）で timer の次回と重ならないことを確かめる: `systemctl --user list-timers slacklogger-admission-renew.timer`
3. 実行する: `systemctl --user start --no-block slacklogger-admission-renew.service`（timer と同じ unit の設定で動く）
4. 結果を見る: `~/admission-auto/logs/admission-auto.log` の `event=renewed`、`~/admission-auto/status/last.json`。`event=stop` なら `docs/ops/admission-auto-renew.md` の「異常時の見方」。
5. 第4節の監視で、最短の `fresh_until` が約7日先になったことを確かめる。

### B. 手動で生成・適用する

1. 利用者の承認を得る（実 Slack への接続、DB の更新、バックアップ）。
2. バックアップを取る（既存の承認済みの手段。少なくとも `public_collection_target_admissions` の退避。接続文字列はこの文書や SQL に書かない）。
3. 現行の計画を確かめる: `systemctl show -p ExecStart --value slacklogger-k22-public-collector` の `--plan` と `--plan-sha256`。対象リストはこの計画の全対象から作り、承認行と一致することを確かめる。
4. facts を作る（第3節）。取得の開始時刻を `--checked-at` に使う。
5. 生成する（WSL の `/home/slackdev/projects/slacklogger` などリポジトリと同じ版で）。

   ```text
   python3 -B scripts/renew_public_admission.py \
     --plan <計画ファイルの絶対パス> --plan-sha256 <計画のSHA-256> \
     --targets <対象リストの絶対パス> --targets-sha256 <SHA> \
     --facts <facts の絶対パス> --facts-sha256 <SHA> \
     --checked-at <facts 取得開始の RFC3339 UTC> \
     --out-dir <0700 の絶対パス（リポジトリ外）>
   ```

   出力は件数（`counts`）と検証（`validation`）だけを見る。CSV と SQL は表示・貼り付けしない。
6. `renewal-receipt.safe.json` の `counts.renewal_rows` が対象件数と一致し、`validation` の各項目が passed であることを確かめる。
7. dry-run（ROLLBACK）。NixOS から:
   `python3 -B scripts/ops/slacklogger_recover.py --tier 2 --step admission-dry --admission-dir <WSL の out ディレクトリ> --i-have-user-approval "<利用者の回答の文言>" --apply`
   期限切れ後の延長では、ここで事前検査に拒否されないことを必ず確かめる（第2節の既知の不整合）。
8. 利用者の承認を得てから apply（COMMIT）:
   `python3 -B scripts/ops/slacklogger_recover.py --tier 2 --step admission-apply --admission-dir <同じ> --i-have-user-approval "<利用者の回答の文言>" --apply`
   （直近24時間に dry-run が成功した記録があるときだけ実行される）
9. 事後確認（第4節）: 最短の `fresh_until` が新しい値、件数と flags が期待どおり、`expired` が 0。
10. collector の再起動は不要。`validate_target` は毎ターン DB を読むため、次のターンから反映される。blocked のレーンがあれば第6節。

## 6. 期限切れ後の復旧

1. 状態を確かめる: 要約行の `blocked_lanes_total` と、`journalctl -u slacklogger-k22-public-collector` の `admission rejected` の件数（チャンネル名は出さない）。blocked の理由が admission の期限切れか確かめる。
2. 承認を得て、第5節 B で延長する（期限切れの行がある間は A は使えない）。
3. 承認を得て、`--retry-blocked` を一度だけ付けて再起動する。NixOS から:
   `python3 -B scripts/ops/slacklogger_recover.py --tier 2 --step retry-blocked --i-have-user-approval "<利用者の回答の文言>" --apply`
   計画が「必要: いいえ」でも、補完の blocked だけなら `--step retry-blocked` の指定で実行する（期限切れが原因と確かめたとき）。観測の blocked が `store_uncertain` だけなら実行しない（`docs/ops/recovery-playbook.md` §4.7）。
   一時 drop-in（`/etc/systemd/system/slacklogger-k22-public-collector.service.d/90-retry-blocked-once.conf`）を置いて再起動し、最初のラウンドの後に外して元の定義で再起動する。常設しない（`docs/collector.md` の方針）。
4. 確認: 要約行の `blocked_lanes_total` の前後、取得の増分、重複 0、`failed=0`。
5. 注意:
   - 補完レーンの blocked の大半は、admission ではなく Slack の応答の `is_limited`（無料プランの閲覧制限）由来と見られる（推定）。その場合 `--retry-blocked` は効かない（2026-10-30 の試行では約1分で再び blocked になった）。admission の期限切れが原因のときだけ使う。
   - 収集を再起動すると、停止中に期限を過ぎたレーンはすぐ対象になり、最小休止ごとに 1 件ずつ処理される（`restart`）。再起動を重ねない。

## 7. 次回更新日の計算

- 更新期限 = `min(fresh_until)` の2日前（JST の同時刻）。
- 自動延長は、残りが 96 時間以内になった後の最初の 03:30 JST に、生成時刻から7日へ延ばす。通常は期限の3〜4日前に延長される。
- 自動延長が失敗した場合、診断の警告（残り 72 時間以下）で気付ける。その時点で第5節を行えば、期限の2日前に間に合う。

## 8. 承認が必要な項目

- 実 Slack への接続（facts の確認、`conversations.info` の呼び出し）
- owner 接続での dry-run と apply（DB の更新）
- DB のバックアップ
- collector の `--retry-blocked` 付きの一時起動（サービス定義の一時変更を含む）
- 自動延長の停止・再開・再配置（`docs/ops/admission-auto-renew.md`）
