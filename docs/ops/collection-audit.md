# 収集の取りこぼし監査

2026-11-10 作成。収集がどこまで進んでいるか、取りこぼしの疑いがどこにあるかを、本番 DB の読み取りだけで確かめる手順。Slack の ID・チャンネル名・本文は出さない。

## 毎日見るもの（診断に入っている）

`python3 -B scripts/ops/slacklogger_health.py` の、取りこぼしに関わる次の項目。NixOS の `slacklogger-notify.timer` が同じ診断を回す（WARN は件数・区分が変わったときだけ通知し、毎朝の定時の通知で件数が分かる。`docs/ops/recovery-playbook.md` §5）。

- `collector.round`: collector の unit と最新ラウンド。unit が active でないと FAIL、最新ラウンドから 45 分超で WARN。Slack を読めているかは `collector.turns` が見る（最後の成功から 30 分以上で、その間に失敗 5 回以上なら WARN、60 分以上で FAIL）。

- `collector.lag`: 観測の遅れ（`collector_channel_state` の `scan_through`）の中央値・最大・7 日超の件数と、最古の未取得点が Slack 無料プランの 90 日線に達するまでの日数。30 日超のレーン、または線まで 20 日未満で FAIL。blocked でなく取得途中で、cutoff が 1 周期（4 時間）より古いレーン（次の周期に取り直す。待てば戻る）も数える。blocked のレーンは待っても戻らないので、数えない。
- `collector.observation`: 観測レーンの blocked の件数を、理由（`collector_channel_state` の `observation.blocked`）別に出す。1 件以上で WARN、最大の遅れが 30 日超で FAIL。`store_uncertain` は `--retry-blocked` では戻らず、`--reissue-blocked-observation` で取り直す（`docs/ops/recovery-playbook.md` §4.7）。補完レーンの blocked は含まない（`collector.lanes` に件数が出る）。
- `wsl.autoregister`: 新チャンネルの自動登録 timer と直近の実行結果。止まっていれば新しいチャンネルは収集に入らない。
- `backup.age`: NixOS にある暗号化ダンプの新しさ（7 日超で WARN、30 日超または無しで FAIL）と、状態ファイルの直近のダンプの失敗・最後の復元の照合（不一致・失敗・成功から 8 日超で WARN）。次のダンプは `scripts/ops/k22_encrypted_dump.py dump`（`docs/recovery.md`）。
- `attachments.fetch`: 添付の日次取得（NixOS の `slack-attachment-db-refresh`）の最後の成功からの経過。2 日超で WARN、4 日超で FAIL。Slack の無料プランは 90 日を過ぎた添付を返さない。

## 詳しく見るもの（手で実行）

```bash
ssh slacklogger-wsl 'PGSERVICEFILE=~/.config/slacklogger/readonly/pg_service.conf psql service=slacklogger_readonly -X -q -w -v ON_ERROR_STOP=1 -f -' < scripts/ops/collection_audit.sql
```

`scripts/ops/collection_audit.sql` は `BEGIN READ ONLY` で始まり `ROLLBACK` で終わる。出すのは 8 つの集計で、遅れの分布、遅れ 2 日超のレーン（観測 blocked の理由つき）、予定表の取得途中・待つ cutoff・blocked の件数、週次の件数、直近 24 時間の取得量、ページの完全性、保留レコードの理由、削除・空文字化の記録。接続は読み取り専用のロール（[readonly-db-role.md](readonly-db-role.md)）。このロールは本文を読めないので、§8 の「本文なし（visible かつ body 空）」は `-` になる。

## 読み方

- 4 時間周期なので、観測の遅れの中央値は正常なら 4 時間より小さい。直近 200 件より前の親への返信は最大 48 時間後に保存するので、直近 2 日の返信は少なく見えることがある。遅れが周期を大きく超えるレーンだけが問題。
- 週次件数の減少は、まず遅れたレーンの分を差し引いて判断する。2026-11-10 の時点では、遅れ 26 日のレーン 1 本（追いついていた期間は 1 日 43 件）が、10 月下旬からの週次件数の減少の大半を説明した。
- `import_thread_roots` は history ページで見た先頭メッセージ全部の候補表で、返信が無いメッセージも含む。「返信が 0 件の root」が多くても取りこぼしではない。返信の取りこぼしは、週次の `replies` が遅れの解消後も戻らないときに疑う。
- ページの `partial` は添付の未取得（`attachments_unresolved`）が主因で、本文の欠落ではない。本文の欠落の候補は `records_held`（保留レコード）で、理由別に見る。`unknown_subtype` は parser が本文として受け付けない subtype の記録。
- 補完（backfill）レーンの blocked は、無料プランでは 90 日より前を返さないことによる `source_limited` が大半で、情報として扱う。観測レーンの blocked は情報として扱わない。§2 に出る遅れ 2 日超のレーンで、理由が `-` でないものが対象。遅れは日ごとに増える。

## 2026-11-10 の結果（要点）

- 遅れ 2 日超は 16 レーン。最大 26.4 日（b745a06d。10-14 から）。90 日線まで 64 日。
- 取りこぼしの直接の証拠は無し。週次件数の減少は遅れたレーンで説明がつく見込み（追いついた後に再集計する）。
- 保留は直近 30 日で `unknown_subtype` 368 件、`unsupported_shape` 4 件。削除・空文字化の記録は 0、placeholder は 1。
- 速度の制約は Slack ではなく窓設定だった。同日に `continuation_gap_seconds` を 900→60 秒へ変更し、取得途中のレーンは毎分 1 要求で進むようになった（[収集](../collector.md) の「速度の設定と Slack の制限」）。
