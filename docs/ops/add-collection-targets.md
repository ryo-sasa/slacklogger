# 収集対象の追加（手動・計画 SHA 移行） 運用手順

bot が参加済みの公開・非公開チャンネルを、手で収集対象へ加える手順。新しい計画・窓・承認行・予定表を、収集を止めた1トランザクションで入れ替える。

- 通常は自動登録（`docs/ops/auto-register-new-channels.md`）が同じ経路で行う。手で行うのは、自動登録が止まっているとき、自動登録の既定（窓の値、非公開の方針 `keep`、1回 32 件）と違う追加をするとき、利用者が手動を指示したとき。
- 現在の計画・窓・件数・drop-in は `.local-notes/CURRENT.md`（Git 管理外）を見る。
- ID・チャンネル名・UUID・秘密値・接続文字列は書かない。記録は件数と SHA-256 の接頭辞だけ。

## 要点

- 生成ツールは `scripts/generate_target_addition_migration.py`（allocate / preview / forward / backward）。公開・非公開とも同じ経路。1回の上限は 64 件。DB・Slack・ネットワークに接続せず、SQL も実行しない。
- 本番（周期 4 時間、収集のバンドル `a0774f0f77bb`）では、本番の `~/auto-register/tool/scripts/` と同じ版を使う（版は `docs/ops/auto-register-new-channels.md` の表）。
- 停止は数分（実績 2〜3 分）。窓だけの変更（`docs/ops/window-only-change.md`）と同時に行わない。1回に1つの変更にする。
- 本番の操作は1つの担当だけが行う。各段階の前に利用者の承認を得て、回答の文言をそのまま記録する。

## 1. 変わるもの

| 項目 | 変更 | 作り方 | 再起動 |
|---|---|---|---|
| 計画 | 既存 + 追加 | forward | 収集 |
| 窓 | 追加分は指定の窓、既存と共通値は不変 | forward | 収集 |
| 承認行 | 既存は新しい計画 SHA へ移す、追加分を入れる | SQL（停止中、1トランザクション） | — |
| チャンネル・対象 | 追加分を入れる（`--additions-enabled true` なら同じトランザクションで有効化） | SQL | — |
| 予定表 | 1行を新しい識別へ入れ替える。保留・失敗・完了・窓の状態は引き継ぐ | SQL | — |
| 収集の起動引数 | drop-in で `--plan` / `--plan-sha256` / `--windows` / `--windows-sha256` だけを差し替える（バンドルは変えない） | 手作業（root） | 収集 |
| directory 設定 | 追加分を含む新しい設定 | forward | directory |
| membership 設定 | 追加分を含む新しい設定 | forward | membership |
| admission の自動延長 | 変更不要（現行の世代に追従する） | — | — |
| 自動登録 | 世代の記録が古くなる | timer を止め、後で作り直す | — |

- directory は有効な対象だけを採用する。DB で有効化した後に directory を再起動する（順序が逆だと追加分は採用されない）。
- 自動延長が新しい世代を見つけられるように、計画と窓は `~/.config/slacklogger/public/` に `public-collection-plan*.json`、`public-collector-windows*.json` の名前で置く。

## 2. 承認の段階

- A（決定）: 追加する対象と件数、対応証跡（`mapping_evidence_hash`）の値（所有者が与える。受領記録に「未検証」と残す）、窓の値、一括有効化か段階的か、非公開の方針（`--policy-mode keep` / `enable`）。
- B（準備。読み取り・オフライン・隔離リハーサル）: 候補の確認、facts、生成、バックアップ、隔離 DB でのリハーサル。
- C（停止と適用）: 収集の停止（root）、所有者 dry-run、apply。
- D（配置と起動）: 計画・窓・設定の配置、drop-in、daemon-reload、収集の起動、directory と membership の再起動。
- E（任意・別段階）: 段階的に有効化する場合の有効化。

公開の追加の証拠の種別ラベルは未定義。2026-11-05 の公開 13 件の追加では非公開用のラベルを流用した（所有者の確認は未済）。

## 3. 準備（停止の前。収集は動かしたまま）

1. 現状を読み取りで控える: `systemctl show -p ExecStart --value slacklogger-k22-public-collector`、`systemctl cat slacklogger-k22-public-collector`（drop-in の一覧と最後に効く `ExecStart`）、計画と窓の SHA-256、要約行の `enabled_targets`・`blocked_lanes_total`・`failed_lanes_total`・`pending_lanes_total`、admission の最短期限（停止から確認までの間に切れないこと。`docs/ops/admission-renewal-runbook.md` 第4節）。
2. 候補を確かめる（読み取り）: `conversations.list`（公開と非公開、3秒間隔）と登録済みの ID を比べる。判定は `scripts/detect_new_channels.py` の `classify`（参加済み・未登録・未アーカイブ・共有なし・一般チャンネル以外）。
3. 割り当て（allocate）: 入力は `{"channels": [{"slack_channel_id", "channel_kind", "mapping_evidence_hash"}]}`。

   ```sh
   python3 -I -B <版>/scripts/generate_target_addition_migration.py allocate \
     --existing-plan <現行の計画> --existing-plan-sha256 <SHA> \
     --input <入力> --input-sha256 <SHA> --out-dir <所有者0700の新規ディレクトリ>
   ```

   出力の `additions-map.json` を forward に渡す。追加分の metadata（`{"version": 1, "channels": [...]}`。名前を含むので WSL の 0600 のファイルだけに置く）も用意する。
4. preview: forward と同じ入力で、新しい計画 SHA・識別・件数を出す（書き込みなし）。
5. facts（承認行の入力）: 追加分に `conversations.info` を3秒間隔で呼び（判定は `docs/ops/admission-renewal-runbook.md` 第3節）、`{"version": 1, "collection_plan_sha256": <新しい計画の SHA>, "checked_at", "fresh_until", "channels": {...}}` を作る。`checked_at` は forward と同じ値、`fresh_until` は `checked_at` から7日以内。
6. バックアップ: `~/target-add-backup-<日付>`（0700）に、全体 dump、6表の dump（`public_collection_target_admissions`、`collection_targets`、`channels`、`workspace_directory_targets`、`public_collector_schedule`、`private_channel_policies`）、計画・窓・設定、unit と drop-in の写し、`SHA256SUMS`。env ファイルは含めない。
7. リハーサル: WSL の隔離 DB（Unix ソケットだけの使い捨てクラスタ）に全体 dump を戻し、dry → apply → 二重の apply が拒否される（rc 3）→ backward の dry と apply で識別が戻る、を確かめる。終わったら隔離データを消す。
8. timer: 自動登録の timer を止める（実行中なら終わるのを待つ）。停止区間が 03:30 JST をまたぐなら admission の timer も止める。

## 4. 本番の適用（承認 C・D）

root の操作は Windows 側から1コマンドずつ行う（`ssh slacklogger-win` の後、`wsl -d Ubuntu-24.04 -u root -- <コマンド>`）。

1. 停止: `systemctl stop slacklogger-k22-public-collector.service`。`is-active` が inactive。停止時刻 T を控える。
2. 予定表の書き出し（停止中、読み取り。出力は 0600）:

   ```sql
   SELECT json_build_object('schedule_sha256', schedule_sha256, 'source_team_id', source_team_id,
     'state_json', state_json, 'state_md5', md5(state_json::text))::text
   FROM public_collector_schedule WHERE workspace_id = '<ワークスペースID>';
   ```

3. forward（停止中の書き出しで作る）:

   ```sh
   python3 -I -B <版>/scripts/generate_target_addition_migration.py forward \
     --out-dir <0700の新規> --label <ラベル> \
     --old-plan <現行の計画> --old-plan-sha256 <SHA> --old-windows <現行の窓> --old-windows-sha256 <SHA> \
     --old-schedule-export <書き出し> --old-schedule-export-sha256 <SHA> \
     --old-metadata <既存の metadata> --old-metadata-sha256 <SHA> \
     --additions-map <allocate の出力> --additions-map-sha256 <SHA> \
     --additions-metadata <追加分の metadata> --additions-metadata-sha256 <SHA> \
     --additions-bootstrap-start 1710918000.000000 --additions-observation-start 1789887600.000000 \
     --additions-backfill-oldest 1710918000.000000 --additions-backfill-latest 1789887600.000000 \
     --additions-enabled true --policy-mode keep \
     --now <T の RFC3339 UTC> --now-ts <T の Slack TS> --checked-at <facts と同じ> \
     --admission-facts <facts> --admission-facts-sha256 <SHA> \
     --directory-settings <現行の directory 設定> --directory-settings-sha256 <SHA> \
     --membership-settings <現行の membership 設定> --membership-settings-sha256 <SHA>
   ```

   窓の4値は自動登録の既定と同じ。`--additions-enabled true` は1回の停止で済む。出力は計画・窓（`public-collection-plan-<ラベル>.json` など）、`cutover-dry.sql` / `cutover-apply.sql`、directory と membership の設定、`addition-migration-receipt.safe.json`。
4. 所有者 dry-run: 出力ディレクトリで `psql -X -v ON_ERROR_STOP=1 -f cutover-dry.sql`（所有者接続。`~/plan-migration-2026-10-24/tools/owner-psql.sh` などの既存の経路）。終了コード 0、最後は ROLLBACK。
5. apply（承認後）: 同じ方法で `cutover-apply.sql`。終了コード 0。
6. 事後確認（SELECT のみ。`BEGIN READ ONLY`）: 承認行が全件で新しい計画 SHA（旧 0、期限切れ 0）、対象とチャンネルが期待の件数（有効数）、予定表1行で識別が受領記録の値、承認行の guard トリガーが有効（`O`）。
7. 配置: 計画・窓を `~/.config/slacklogger/public/`（0600、既存は消さない）、directory と membership の設定を `~/.config/slacklogger/team-directory/`、`~/.config/slacklogger/team-membership/` へ。
8. 収集の drop-in（root）: `/etc/systemd/system/slacklogger-k22-public-collector.service.d/<NN>-plan-<ラベル>.conf`。NN は既存の最後より大きく、60 より小さい番号（自動登録の `60-auto-gen-NNNN.conf` が後に効く）。内容は現行と同じバンドルの行で、計画と窓の4つの引数だけを新しい値にする。`--retry-blocked` は付けない。

   ```ini
   [Service]
   ExecStart=
   ExecStart=/home/slackdev/slacklogger-collector-runtime-<現行の12桁>/bin/slacklogger slack-collect-public --plan <計画> --plan-sha256 <SHA> --windows <窓> --windows-sha256 <SHA>
   ```

9. `systemctl daemon-reload`、`systemctl show -p ExecStart --value` で新しい値を確かめてから `systemctl start slacklogger-k22-public-collector.service`。
10. directory と membership（slackdev の user unit）: 新しい設定を指す drop-in（例: `~/.config/systemd/user/slacklogger-team-directory.service.d/<NN>-settings-<ラベル>.conf`）を置く。各バイナリの `--config <設定> check` で事前に検査し、`systemctl --user daemon-reload`、directory → membership の順に `systemctl --user restart`。
11. 後始末: admission の timer を止めていたら再開する。自動登録は世代を作り直してから再開する（`docs/ops/auto-register-new-channels.md`「本番と合わせておくこと」）。

## 5. 確認項目

- 起動直後: active、NRestarts 0。最初の要約行は起動から 7〜15 分後のことがある。判断は 30 分以上経ってから。
- 1時間後: ラウンドが増える、`admission rejected`・識別の不一致・429 が 0、blocked・failed・pending が停止前と大きく違わない。
- admission の自動延長が新しい世代を見つけること: `python3 -I -B ~/admission-auto/admission_auto_renew.py --dry-run --ignore-window` で `identity_ok` と `precheck_ok`（Slack の読み取りを伴う。172 件で約 9 分）。`--dry-run` だけでは期限が遠いと `not_due` で終わり、照合まで進まない。
- 6時間後: `workspace_directory_targets` に追加分が入る（directory の周期は6時間）。
- 4時間後: 追加分の初回の観測が済む（開始枠により最大 4 時間かかる）。
- 48時間後: membership が追加分を一周する。

## 6. 戻し

1. apply の前（dry 中・COMMIT の前）: 自動で ROLLBACK。何もしない。
2. apply の後・収集を起動する前: 適用後の予定表を書き出し、backward を作る → `rollback-dry.sql` → `rollback-apply.sql` → drop-in を削除 → daemon-reload → 元の `ExecStart` で起動。
3. 起動した後: 収集を止める → 予定表を書き出し直して backward を作り直す（起動中の進みを引き継ぐ）→ dry → apply → drop-in を削除 → daemon-reload → 起動。directory と membership は追加した drop-in を外して再起動する。

```sh
python3 -I -B <版>/scripts/generate_target_addition_migration.py backward --out-dir <0700の新規> \
  --current-plan <新しい計画> --current-plan-sha256 <SHA> --current-windows <新しい窓> --current-windows-sha256 <SHA> \
  --current-schedule-export <書き出し> --current-schedule-export-sha256 <SHA> \
  --target-plan <元の計画> --target-plan-sha256 <SHA> --target-windows <元の窓> --target-windows-sha256 <SHA> \
  --now-ts <Slack TS>
```

- 承認行は削除できない（guard）。追加分の承認行は残るが、元の計画 SHA では使われない。追加分の対象は backward が無効にする。チャンネル行は残る。非公開の方針は backward では変えない。

## 7. 注意（過去の追加から）

- 収集を再起動すると、停止中に期限を過ぎたレーンはすぐ対象になり、最小休止ごとに 1 件ずつ処理される（`apps/slacklogger/src/public_collector_schedule.rs` の `restart`）。停止と起動の回数を増やさない。
- 窓は生成ツールで作る。手で編集した窓は、Rust 側と同じ検査を通っていない（2026-10-13 の展開では手編集の窓を使い、検査を別に行う必要が残った）。
- 追加分の過去ログ（補完）は既存の待ち行列の後ろに入る。補完に割り当てられるのは観測4回に1ターン。
- facts の取得は 1 件 3〜17 秒。停止の前に済ませ、停止中は生成と SQL だけにする。
- 旧ログ（エクスポート）の取込は別の手順（`scripts/run_public_native_import.py`）。行うなら、件数の数え方（集計の規則）を投入の前に揃え、最小の分割で1件あたりの時間を測ってから全体を見積もる。再開時は同じ `--observed-at` を使う。
