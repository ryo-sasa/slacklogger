# 収集の窓だけの変更（最小休止など） 運用手順

公開収集の窓の共通値（最小休止など）だけを変える手順。計画・承認行・対象・チャンネルは変えない。予定表の識別は窓の値から計算されるため、収集を止めて予定表の1行を新しい識別へ入れ替え、drop-in で窓だけを差し替えて起動する。

- 現在の窓の値は `docs/collector.md` の表を見る。この文書の値は手順の例。
- ID・チャンネル名・UUID・秘密値・接続文字列は書かない。記録は件数と SHA-256 だけ。

## 要点

- 生成ツールは `scripts/generate_window_only_migration.py`（`generate-window-only-migration-v3`。make-windows / forward / backward）。計画の検査は同じディレクトリの `generate_public_collection_plan.py` を使う。
- 変えられる値: `minimum_turn_gap_seconds`、`continuation_gap_seconds`、`round_interval_seconds`、`turn_timeout_seconds`、`max_turns_per_round`、`page_requests_per_turn`、`method_minimum_intervals_ms`。`overlap_seconds` と各対象の窓（bootstrap、observation、backfill、enabled）は変えない。`interval_seconds` は、周期の違うバンドルに切り替えるときだけ変える（172800 と 14400 の間）。このときは、待っているレーンの次回の時刻と、収集の状態の行の周期も同じトランザクションで書き換え、行の数を `--collector-state-rows` で渡す。
- 本番のバイナリ（バンドル `a0774f0f77bb`）が起動時に検査する窓の規則（`PublicCollectorWindows::validate`）:
  - `interval_seconds` は 14400 だけ。
  - `minimum_turn_gap_seconds` は 10〜3600 秒、かつ 14400 ÷ 対象数 以下（172 件なら 83 秒）。
  - `continuation_gap_seconds` は最小休止以上 3600 以下。
  - `overlap_seconds` は 1〜3600、`round_interval_seconds` は 5〜60。
  - `max_turns_per_round` は 1、`page_requests_per_turn` は 1〜10、`turn_timeout_seconds` は 1〜180。
  - `method_minimum_intervals_ms` は 8 個すべて 1〜3600000。
  - 規則に外れる窓は起動時に拒否される。ツールの検査はこれと同じ範囲に合わせてある。
- 運用の値は規則とは別に決める。現在は最小休止 10 秒、継続休止 10 秒、history・replies の方式別の最小間隔 5000 ms（各メソッド毎分 12 回が上限）。値の一覧は `docs/collector.md`。
- 周期（4 時間）はバイナリに固定されている。周期を変えるには新しいバンドルが要り、窓だけの変更では済まない。
- 周期を変えないときの forward と backward は、予定表の状態を識別の欄のほかは変えずに引き継ぐ。レーンの次回期限も変えない。
- admission の自動延長は、新しい窓を `~/.config/slacklogger/public/public-collector-windows*.json` の名前で置けば追従する（計画は変わらない）。
- 自動登録は、記録している窓が古くなる。先に timer を止め、変更の後に世代を作り直してから再開する（`docs/ops/auto-register-new-channels.md`）。
- 本番の操作は1つの担当だけが行う。停止・dry-run・apply・起動の各段階の前に利用者の承認を得て、回答の文言をそのまま記録する。`--retry-blocked` は付けない（別の承認）。

## 1. 着手前の読み取り（停止の前）

1. 稼働状態を控える: `systemctl show -p ExecStart --value slacklogger-k22-public-collector.service`、`systemctl cat`（drop-in の一覧）、計画と現行の窓の SHA-256。
2. 要約行を控える: `enabled_targets`、`blocked_lanes_total`、`failed_lanes_total`、`pending_lanes_total`。
3. 承認行の最短期限が、停止から起動後の確認までより十分先であること（`docs/ops/admission-renewal-runbook.md` 第4節）。
4. 予定表が1行であること（件数だけを見る）。
5. WSL が安定していること（keepalive が動いている、直近に停止が無い）。停止の途中で WSL が止まると、予定表と drop-in が食い違って起動できなくなりうる。

## 2. バックアップ（停止の前。所有者、0600、リポジトリ外）

1. 全体のバックアップ。
2. 表ごとの dump（`pg_dump --format=custom`）: `public_collection_target_admissions`、`collection_targets`、`channels`、`workspace_directory_targets`、`public_collector_schedule`、`private_channel_policies`。
3. unit と drop-in の写し（`systemctl cat` の出力と `SHA256SUMS` を添える）。

## 3. 新しい窓の生成（make-windows。オフライン）

```sh
python3 -I scripts/generate_window_only_migration.py make-windows \
  --out-dir <0700 の既存ディレクトリ> \
  --plan <現行の計画> --plan-sha256 <SHA> \
  --base-windows <現行の窓> --base-windows-sha256 <SHA> \
  --out-name public-collector-windows-<ラベル>.json \
  --minimum-turn-gap-seconds <新しい値> \
  --now-ts "$(date +%s).000000"
```

- 出力: 新しい窓（0600）と `windows-receipt.safe.json`。標準出力は SHA-256 と件数だけ。`windows_sha256` を控える。
- 指定しない値と各対象の窓は一字も変わらない（ツールが検査する）。上の「窓の規則」に収まっていることを自分でも確かめる。

## 4. リハーサル（必須。本番ではない）

その時点の全体 dump を WSL の隔離 DB（Unix ソケットだけの使い捨てクラスタ）に戻し、停止中と同じ書き出しで forward → `window-cutover-dry.sql`（0）→ `window-cutover-apply.sql`（0）→ 二重の apply が拒否される（rc 3）→ backward の dry と apply で識別が戻る、を確かめる。終わったら隔離データを消す。

## 5. 本番の適用（各段階は承認を取る）

root の操作は Windows 側から1コマンドずつ（`ssh slacklogger-win` の後、`wsl -d Ubuntu-24.04 -u root -- <コマンド>`）。

1. timer を止める: 自動登録（実行中なら終わるのを待つ）。停止区間が 03:30 JST をまたぐなら admission の自動延長も。
2. 承認 A（停止）: `systemctl stop slacklogger-k22-public-collector.service`、`is-active` が inactive。停止時刻 T を控える。
3. 予定表を書き出す（停止中、読み取り、0600）:

   ```sql
   SELECT json_build_object('schedule_sha256', schedule_sha256, 'source_team_id', source_team_id,
     'state_json', state_json, 'state_md5', md5(state_json::text))::text
   FROM public_collector_schedule WHERE workspace_id = '<ワークスペースID>';
   ```

4. forward を生成する（停止中の書き出しで。収集が動いている間の書き出しは使わない）:

   ```sh
   python3 -I scripts/generate_window_only_migration.py forward \
     --out-dir <0700 の新規ディレクトリ> \
     --plan <計画> --plan-sha256 <SHA> \
     --current-windows <現行の窓> --current-windows-sha256 <SHA> \
     --target-windows <新しい窓> --target-windows-sha256 <SHA> \
     --schedule-export <書き出し> --schedule-export-sha256 <SHA> \
     --now-ts <T の秒>.000000
   ```

   出力: `window-cutover-dry.sql`、`window-cutover-apply.sql`、`wo-*.sql`、`wo-params.csv`、`wo-schedule-state.csv`、`window-receipt.safe.json`（0600）。受領記録の `facts.current_identity_sha256` と `facts.target_identity_sha256` を控える。生成時に、書き出しの識別が現行の窓から再現できること、SQL が予定表だけに書くことを検査する。
5. 承認 B（dry-run）: 出力ディレクトリで `psql -X -v ON_ERROR_STOP=1 -f window-cutover-dry.sql`（所有者接続）。終了コード 0、最後は ROLLBACK。収集が止まっていなければ `wo_precheck_collector_running` で止まる（正しい動作）。
6. 承認 C（apply）: 同じ方法で `window-cutover-apply.sql`。1トランザクションで予定表の旧い行を消し、新しい識別の行を入れる。事後検査が一つでも違えば全体が巻き戻る。
7. 新しい窓を `~/.config/slacklogger/public/public-collector-windows-<ラベル>.json`（slackdev、0600）に置く。既存の窓は消さない。
8. drop-in（root）: `/etc/systemd/system/slacklogger-k22-public-collector.service.d/<NN>-windows-<ラベル>.conf`。NN は既存の最後より大きく 60 より小さい番号（自動登録の `60-auto-gen-NNNN.conf` が後に効く）。現在の `ExecStart` の行から `--windows` と `--windows-sha256` だけを差し替える。

   ```ini
   [Service]
   ExecStart=
   ExecStart=<現在の ExecStart と同じ行。--windows と --windows-sha256 だけ新しい値>
   ```

9. `systemctl daemon-reload`。`systemctl show -p ExecStart --value` で窓と SHA-256 が新しい値、バンドルと計画が変わっていないことを確かめる。
10. 承認 D（起動）: `systemctl start slacklogger-k22-public-collector.service`。
11. timer を戻す: admission の自動延長を再開する。自動登録は世代を作り直してから再開する。

## 6. 確認項目

SQL（読み取り。`BEGIN READ ONLY`）:
- 予定表1行。`schedule_sha256` と `state_json` の `identity` が受領記録の `target_identity_sha256`。
- 承認行の件数・計画 SHA・期限切れ 0 が変更前と同じ。guard が有効（`O`）。対象の有効件数が同じ。

ログ（件数だけ）:
- `admission rejected`、識別の不一致、予定表の検査の失敗、429 が 0。
- 要約行の `targets`・`enabled_targets` が変更前と同じ、`failed=0`、`blocked_lanes_total` が変更前から増えていない。
- 変更の効果（例: ターン間隔の中央値が新しい最小休止の近くになる）。
- admission の自動延長の照合: `python3 -I -B ~/admission-auto/admission_auto_renew.py --dry-run --ignore-window` で `identity_ok`（Slack の読み取りを伴う）。

起動後 60 分は担当が見続ける。戻す基準（例: 429 が出た、エラーや識別の不一致が出た、観測の成功が続けて 0 件）を始める前に決めておく。失敗の理由は journal の `turn_failed` の行で読む。

## 7. 戻し

予定表の識別を元の窓のものに戻さないと、元の窓では起動できない（識別の不一致で拒否される）。

- apply の前: 何もしない（dry は自動で ROLLBACK）。
- apply の後・起動の前: 予定表を書き出す → backward を生成 → `window-rollback-dry.sql` → `window-rollback-apply.sql` → drop-in を削除 → daemon-reload → 元の `ExecStart` で起動。
- 起動の後: 承認を得て停止し、書き出しを取り直してから上と同じ（起動中に進んだ状態も引き継がれる）。

```sh
python3 -I scripts/generate_window_only_migration.py backward \
  --out-dir <0700 の新規ディレクトリ> \
  --plan <計画> --plan-sha256 <SHA> \
  --current-windows <新しい窓> --current-windows-sha256 <SHA> \
  --target-windows <元の窓> --target-windows-sha256 <SHA> \
  --schedule-export <書き出し> --schedule-export-sha256 <SHA> \
  --now-ts <秒>.000000
```

## 8. 注意

- 1回に1つだけ変える。バンドル・周期・方式別の間隔を同時に変えると、切替後の不調の原因を切り分けられない。
- バンドルを替える変更は、正式な検証を通してから行う。バンドルに固定した部品（自動登録の drop-in の雛形と特権の補助、admission の自動延長の planlib の SHA）も同時に直す。
- 止めた timer は、終わったら必ず戻す。
- 最小休止を短くしても、観測の遅れ（中央値）はほぼ変わらない。遅れは周期（4 時間）で決まる。
- 最小休止を短くするとターン数が増え、Slack の共有の呼び出し予算（`method_minimum_intervals_ms`）に近づく。429 を見張る。
